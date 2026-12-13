use super::heuristics::{
    contains_banned_owner_label, contains_pii, format_peer_bot_transcript_line,
    is_invalid_non_alias_note, is_memory_meta_chatter, is_substantive_human_message,
};
use super::memory_guard::{
    is_blocked_note_fields, is_blocked_profile_fields, is_cross_user_summary_bleed,
    is_invalid_alias_note, is_peer_bot_misattributed_to_self, normalize_distilled_note_topic_key,
    record_accepted_profile_in_place, sanitize_combined_aliases,
    scrub_cross_user_alias_claims_in_summary,
};
use super::BridgeService;
use crate::config::BridgeConfig;
use crate::models::Scene;
use crate::store::{
    format_existing_profiles_for_distill_with_speakers, normalize_relation_node,
    RelationUpsertInput, BOT_RELATION_NODE,
};
use crate::util::{local_fixed_offset, lock_unpoisoned};
use crate::vcp::DistilledMemoryBatch;
use chrono::TimeZone;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tracing::{info, warn};

const MIN_SUBSTANTIVE_HUMAN_MSGS_FOR_AUTO_DISTILL: usize = 12;
const PRIVATE_AUTO_DISTILL_TURNS: usize = 12;
const MIN_SUBSTANTIVE_PRIVATE_TURNS_FOR_AUTO_DISTILL: usize = 3;
const DISTILL_FETCH_BATCH_CAP: usize = 160;

/// RAII 作用域在途守卫：哪怕后台任务发生意外 panic 也确保释放 inflight 锁，永不死锁某个群的记忆提炼。
pub(super) struct InflightScopeGuard {
    set: Arc<Mutex<HashSet<String>>>,
    scope: String,
}

impl InflightScopeGuard {
    pub(super) fn acquire(set: &Arc<Mutex<HashSet<String>>>, scope: &str) -> Option<Self> {
        let mut guard = lock_unpoisoned(set);
        if guard.insert(scope.to_string()) {
            Some(Self {
                set: set.clone(),
                scope: scope.to_string(),
            })
        } else {
            None
        }
    }
}

impl Drop for InflightScopeGuard {
    fn drop(&mut self) {
        lock_unpoisoned(&self.set).remove(&self.scope);
    }
}

impl BridgeService {
    pub(super) fn note_group_message_for_memory(&self, group_id: &str) {
        if !self.cfg.enable_long_term_memory {
            return;
        }
        let scope = format!("group_{group_id}");
        let state = match self.store.increment_memory_pending(&scope) {
            Ok(st) => st,
            Err(err) => {
                warn!(scope = %scope, error = %err, "持久化累加群聊记忆计数失败");
                return;
            }
        };
        if self.cfg.memory_distill_batch_size == 0 {
            return;
        }
        let now_ts = self.now_ts();
        let interval_ok = state.last_distill_ts <= 0
            || now_ts.saturating_sub(state.last_distill_ts)
                >= self.cfg.memory_distill_min_interval_secs;
        if state.pending_count >= self.cfg.memory_distill_batch_size && interval_ok {
            self.spawn_group_memory_distill(scope, group_id.to_string(), false);
        }
    }

    pub(super) fn note_private_message_for_memory(
        &self,
        scope: &str,
        owner_id: &str,
        owner_name: &str,
        explicit: bool,
    ) {
        if !self.cfg.enable_long_term_memory {
            return;
        }
        let state = match self.store.increment_memory_pending(scope) {
            Ok(st) => st,
            Err(err) => {
                warn!(scope = %scope, error = %err, "持久化累加私聊记忆计数失败");
                return;
            }
        };
        if explicit {
            self.spawn_private_memory_distill(
                scope.to_string(),
                owner_id.to_string(),
                owner_name.to_string(),
                true,
            );
            return;
        }
        if self.cfg.memory_distill_batch_size == 0 {
            return;
        }
        let private_batch = self
            .cfg
            .memory_distill_batch_size
            .min(PRIVATE_AUTO_DISTILL_TURNS);
        let now_ts = self.now_ts();
        let interval_ok = state.last_distill_ts <= 0
            || now_ts.saturating_sub(state.last_distill_ts)
                >= self.cfg.memory_distill_min_interval_secs;
        if state.pending_count >= private_batch && interval_ok {
            self.spawn_private_memory_distill(
                scope.to_string(),
                owner_id.to_string(),
                owner_name.to_string(),
                false,
            );
        }
    }

    pub(super) fn spawn_group_memory_distill(
        &self,
        scope: String,
        group_id: String,
        explicit: bool,
    ) {
        let Some(inflight_guard) = InflightScopeGuard::acquire(&self.memory_distill_inflight, &scope)
        else {
            if explicit {
                lock_unpoisoned(&self.explicit_distill_pending).insert(scope);
            }
            return;
        };
        let svc = self.clone();
        tokio::spawn(async move {
            let _guard = inflight_guard;
            let mut cur_explicit = explicit;
            for _pass in 0..3 {
                let state = svc.store.get_memory_distill_state(&scope).unwrap_or_default();
                let rows = svc
                    .store
                    .list_group_messages_after_id(&group_id, state.last_msg_id, DISTILL_FETCH_BATCH_CAP)
                    .unwrap_or_default();
                if rows.is_empty() {
                    break;
                }
                let max_id = rows.last().map(|r| r.id).unwrap_or(state.last_msg_id);
                let now_ts = svc.now_ts();
                let substantive_count = rows
                    .iter()
                    .filter(|r| {
                        is_substantive_human_message(&r.sender_id, r.is_bot_self, &r.content, &svc.cfg)
                    })
                    .count();
                let min_sub = svc
                    .cfg
                    .memory_distill_batch_size
                    .clamp(2, MIN_SUBSTANTIVE_HUMAN_MSGS_FOR_AUTO_DISTILL);

                let remaining = if !cur_explicit && substantive_count < min_sub {
                    let rem = svc
                        .store
                        .advance_memory_distill_state_consumed(&scope, max_id, rows.len(), now_ts)
                        .unwrap_or(0);
                    info!(
                        scope = %scope,
                        fetched = rows.len(),
                        substantive = substantive_count,
                        remaining = rem,
                        "本批有效人类消息不足阈值，已推进水位线并跳过记忆提炼 LLM 调用"
                    );
                    rem
                } else {
                    let offset = local_fixed_offset(svc.cfg.timezone_offset_hours);
                    let bot_name = svc.cfg.bot_primary_name();
                    let mut active_uids: Vec<String> = Vec::new();
                    let transcript: String = rows
                        .iter()
                        .filter(|r| r.is_bot_self || !svc.cfg.blocked_bot_qq.contains(&r.sender_id))
                        .map(|r| {
                            let is_peer = !r.is_bot_self && svc.cfg.peer_bot_qq.contains(&r.sender_id);
                            if !r.is_bot_self && !is_peer && !active_uids.iter().any(|u| u == &r.sender_id) {
                                active_uids.push(r.sender_id.clone());
                            }
                            let time_str = offset
                                .timestamp_opt(r.timestamp, 0)
                                .single()
                                .map(|dt| dt.format("%H:%M:%S").to_string())
                                .unwrap_or_else(|| "--:--:--".to_string());
                            if r.is_bot_self {
                                format!("[{time_str}] {bot_name}(我): {}", r.content)
                            } else if is_peer {
                                format_peer_bot_transcript_line(&time_str, &r.sender_name, &r.content, true)
                            } else {
                                format!("[{time_str}] {}(QQ:{}): {}", r.sender_name, r.sender_id, r.content)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    let mut existing = format_existing_profiles_for_distill_with_speakers(
                        &svc.store,
                        &scope,
                        &active_uids,
                    );
                    if let Some(rel_ref) = svc
                        .store
                        .format_existing_relations_for_distill(&scope, &active_uids, now_ts)
                    {
                        if !existing.is_empty() {
                            existing.push_str("\n\n");
                        }
                        existing.push_str(&rel_ref);
                    }
                    match svc
                        .vcp
                        .distill_memories(Scene::Group, &scope, &existing, &transcript, cur_explicit)
                        .await
                    {
                        Ok((batch, usage)) => {
                            let _ = svc.store.record_distill_usage(&usage, now_ts);
                            let (p_cnt, n_cnt, r_cnt) =
                                svc.apply_distilled_batch(&scope, batch, now_ts, cur_explicit);
                            let rem = svc
                                .store
                                .advance_memory_distill_state_consumed(
                                    &scope,
                                    max_id,
                                    rows.len(),
                                    now_ts,
                                )
                                .unwrap_or(0);
                            info!(
                                scope = %scope,
                                explicit = cur_explicit,
                                fetched = rows.len(),
                                remaining = rem,
                                profiles = p_cnt,
                                notes = n_cnt,
                                relations = r_cnt,
                                in_tokens = usage.input_tokens,
                                out_tokens = usage.output_tokens,
                                "后台群聊长期记忆提炼落盘完成"
                            );
                            rem
                        }
                        Err(err) => {
                            let _ = svc.store.touch_memory_distill_backoff(&scope, now_ts);
                            warn!(
                                scope = %scope,
                                error = %err,
                                "后台长期记忆提炼失败，已保留水位线并启动退避冷却防止重试风暴"
                            );
                            break;
                        }
                    }
                };
                if lock_unpoisoned(&svc.explicit_distill_pending).remove(&scope) {
                    cur_explicit = true;
                    continue;
                }
                if rows.len() >= DISTILL_FETCH_BATCH_CAP
                    && remaining >= svc.cfg.memory_distill_batch_size
                {
                    cur_explicit = false;
                    continue;
                }
                break;
            }
        });
    }

    pub(super) fn spawn_private_memory_distill(
        &self,
        scope: String,
        owner_id: String,
        owner_name: String,
        explicit: bool,
    ) {
        let Some(inflight_guard) = InflightScopeGuard::acquire(&self.memory_distill_inflight, &scope)
        else {
            if explicit {
                lock_unpoisoned(&self.explicit_distill_pending).insert(scope);
            }
            return;
        };
        let svc = self.clone();
        tokio::spawn(async move {
            let _guard = inflight_guard;
            let mut cur_explicit = explicit;
            for _pass in 0..3 {
                let state = svc.store.get_memory_distill_state(&scope).unwrap_or_default();
                let turns = svc
                    .store
                    .list_private_turns_after_id(&scope, state.last_msg_id, DISTILL_FETCH_BATCH_CAP)
                    .unwrap_or_default();
                if turns.is_empty() {
                    break;
                }
                let max_id = turns.last().map(|t| t.id).unwrap_or(state.last_msg_id);
                let consumed = turns.len().div_ceil(2);
                let now_ts = svc.now_ts();
                let substantive_count = turns
                    .iter()
                    .filter(|t| {
                        t.role == "user"
                            && is_substantive_human_message(&owner_id, false, &t.content, &svc.cfg)
                    })
                    .count();

                let remaining = if !cur_explicit
                    && substantive_count < MIN_SUBSTANTIVE_PRIVATE_TURNS_FOR_AUTO_DISTILL
                {
                    svc.store
                        .advance_memory_distill_state_consumed(&scope, max_id, consumed, now_ts)
                        .unwrap_or(0)
                } else {
                    let bot_name = svc.cfg.bot_primary_name();
                    let resolved_owner_name =
                        resolve_private_owner_name(&svc.store, &scope, &owner_id, &owner_name);
                    let transcript: String = turns
                        .iter()
                        .map(|t| {
                            if t.role == "user" {
                                format!("{resolved_owner_name}(QQ:{owner_id}): {}", t.content)
                            } else {
                                format!("{bot_name}(我): {}", t.content)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    let active_uids = vec![owner_id.clone()];
                    let existing = format_existing_profiles_for_distill_with_speakers(
                        &svc.store,
                        &scope,
                        &active_uids,
                    );
                    match svc
                        .vcp
                        .distill_memories(Scene::Private, &scope, &existing, &transcript, cur_explicit)
                        .await
                    {
                        Ok((batch, usage)) => {
                            let _ = svc.store.record_distill_usage(&usage, now_ts);
                            let (p_cnt, n_cnt, r_cnt) =
                                svc.apply_distilled_batch(&scope, batch, now_ts, cur_explicit);
                            let rem = svc
                                .store
                                .advance_memory_distill_state_consumed(
                                    &scope,
                                    max_id,
                                    consumed,
                                    now_ts,
                                )
                                .unwrap_or(0);
                            info!(
                                scope = %scope,
                                explicit = cur_explicit,
                                fetched = turns.len(),
                                remaining = rem,
                                profiles = p_cnt,
                                notes = n_cnt,
                                relations = r_cnt,
                                in_tokens = usage.input_tokens,
                                out_tokens = usage.output_tokens,
                                "后台私聊长期记忆提炼落盘完成"
                            );
                            rem
                        }
                        Err(err) => {
                            let _ = svc.store.touch_memory_distill_backoff(&scope, now_ts);
                            warn!(
                                scope = %scope,
                                error = %err,
                                "后台私聊长期记忆提炼失败，已保留水位线并启动退避冷却"
                            );
                            break;
                        }
                    }
                };
                if lock_unpoisoned(&svc.explicit_distill_pending).remove(&scope) {
                    cur_explicit = true;
                    continue;
                }
                if turns.len() >= DISTILL_FETCH_BATCH_CAP && remaining >= PRIVATE_AUTO_DISTILL_TURNS {
                    cur_explicit = false;
                    continue;
                }
                break;
            }
        });
    }

    pub(super) fn resolve_dyn_peer_names(&self, scope: &str) -> Vec<String> {
        scope
            .strip_prefix("group_")
            .map(|gid| {
                self.cfg
                    .peer_bot_qq
                    .iter()
                    .chain(self.cfg.blocked_bot_qq.iter())
                    .map(|qq| self.buffer.resolve_qq_name(gid, &format!("QQ:{qq}")))
                    .filter(|n| !n.trim().is_empty() && !n.starts_with("QQ:"))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn apply_distilled_batch(
        &self,
        scope: &str,
        batch: DistilledMemoryBatch,
        now_ts: i64,
        explicit: bool,
    ) -> (usize, usize, usize) {
        let mut p_cnt = 0usize;
        let mut n_cnt = 0usize;
        let mut r_cnt = 0usize;
        let mut static_changed = false;

        let mut existing_profiles = self.store.list_memory_profiles(scope).unwrap_or_default();
        let existing_notes = self.store.list_memory_notes(scope).unwrap_or_default();
        let dyn_peer_names = self.resolve_dyn_peer_names(scope);

        let mut accepted_summaries: Vec<(String, String)> = Vec::new();
        for p in batch.profiles {
            let uid = p.user_id.trim();
            if !is_allowed_profile_uid(uid, &self.cfg)
                || is_blocked_profile_fields(&p.display_name, &p.aliases, &p.summary)
            {
                warn!(scope = %scope, user_id = %uid, "记忆落盘护栏拦截不合规人物档案");
                continue;
            }
            if is_cross_user_summary_bleed(&p.summary, uid, &existing_profiles, &accepted_summaries)
            {
                warn!(scope = %scope, user_id = %uid, "记忆落盘护栏拦截跨用户模板串写档案");
                continue;
            }
            let old_aliases = existing_profiles
                .iter()
                .find(|ep| ep.user_id == uid)
                .map(|ep| ep.aliases.as_str())
                .unwrap_or("");
            let note_guard = super::deep_distill::collect_note_alias_guard(
                uid,
                &p.display_name,
                &existing_profiles,
                &existing_notes,
            );
            let safe_aliases = sanitize_combined_aliases(
                old_aliases,
                &p.aliases,
                uid,
                &p.display_name,
                &existing_profiles,
                &self.cfg.bot_aliases,
                &dyn_peer_names,
                &note_guard,
            );
            let clean_summary = scrub_cross_user_alias_claims_in_summary(
                &p.summary,
                uid,
                &safe_aliases,
                &existing_profiles,
                &self.cfg.bot_aliases,
                &dyn_peer_names,
                &note_guard.claimed_by_others,
            );
            match self.store.upsert_memory_profile_replacing_aliases(
                scope,
                uid,
                &p.display_name,
                &safe_aliases,
                &clean_summary,
                now_ts,
            ) {
                Ok(true) => {
                    p_cnt += 1;
                    static_changed = true;
                    record_accepted_profile_in_place(
                        &mut existing_profiles,
                        scope,
                        uid,
                        &p.display_name,
                        &safe_aliases,
                        &clean_summary,
                        now_ts,
                    );
                    accepted_summaries.push((uid.to_string(), clean_summary));
                }
                Ok(false) => {}
                Err(err) => warn!(scope = %scope, user_id = %uid, error = %err, "写入人物档案失败"),
            }
        }

        for n in batch.notes {
            let clean_topic_key = normalize_distilled_note_topic_key(&n.topic_key, &n.content);
            if clean_topic_key.is_empty()
                || is_blocked_note_fields(&clean_topic_key, &n.content, &n.keywords)
                || is_invalid_alias_note(&clean_topic_key, &n.content, &dyn_peer_names)
                || is_invalid_non_alias_note(&clean_topic_key, &n.content, &n.keywords, &self.cfg.peer_bot_qq, &self.cfg.blocked_bot_qq)
            {
                warn!(scope = %scope, topic_key = %n.topic_key, "记忆落盘护栏拦截不合规笔记");
                continue;
            }
            match self.store.upsert_memory_note_with_effective_imp(
                scope,
                &clean_topic_key,
                &n.content,
                &n.keywords,
                n.importance,
                now_ts,
            ) {
                Ok((true, eff_imp)) => {
                    n_cnt += 1;
                    if eff_imp >= 5 {
                        static_changed = true;
                    }
                }
                Ok((false, _)) => {}
                Err(err) => {
                    warn!(scope = %scope, topic_key = %n.topic_key, error = %err, "写入长期记忆笔记失败")
                }
            }
        }

        for rel in batch.relations.into_iter().take(6) {
            let (Some(na), Some(nb)) = (
                normalize_relation_node(&rel.from_id, &self.cfg.bot_qq, &self.cfg.bot_aliases),
                normalize_relation_node(&rel.to_id, &self.cfg.bot_qq, &self.cfg.bot_aliases),
            ) else {
                continue;
            };
            let ok_node = |n: &str| n == BOT_RELATION_NODE || is_allowed_profile_uid(n, &self.cfg);
            if !ok_node(&na) || !ok_node(&nb) || na == nb
                || contains_pii(&rel.note) || contains_banned_owner_label(&rel.note)
                || is_memory_meta_chatter(&rel.note) || is_memory_meta_chatter(&rel.contract)
            {
                continue;
            }
            if (na == BOT_RELATION_NODE || nb == BOT_RELATION_NODE)
                && is_peer_bot_misattributed_to_self(
                    &rel.note,
                    &self.cfg.bot_aliases,
                    &dyn_peer_names,
                )
            {
                warn!(scope = %scope, from = %na, to = %nb, note = %rel.note, "关系落盘护栏拦截同行 Bot 误归属至 BOT 边");
                continue;
            }
            let inp = RelationUpsertInput {
                scope, node_a: &na, node_b: &nb, target_strength: rel.strength,
                target_warmth: rel.warmth, target_dominance: rel.dominance,
                contract: &rel.contract, note: &rel.note, now_ts,
            };
            if self.store.upsert_distilled_relation(inp).unwrap_or(false) {
                r_cnt += 1;
            }
        }
        if static_changed || (explicit && (p_cnt > 0 || n_cnt > 0)) {
            self.mark_static_memory_dirty(scope, explicit);
        }
        (p_cnt, n_cnt, r_cnt)
    }
}

fn resolve_private_owner_name(
    store: &crate::store::Store,
    scope: &str,
    owner_id: &str,
    incoming_name: &str,
) -> String {
    let trimmed = incoming_name.trim();
    if !trimmed.is_empty() && trimmed != owner_id && trimmed != "熟人" {
        return trimmed.to_string();
    }
    if let Ok(profiles) = store.list_memory_profiles(scope) {
        if let Some(p) = profiles.into_iter().find(|p| p.user_id == owner_id) {
            let existing = p.display_name.trim();
            if !existing.is_empty() && existing != "熟人" {
                return existing.to_string();
            }
        }
    }
    "朋友".to_string()
}

pub(super) fn is_allowed_profile_uid(uid: &str, cfg: &BridgeConfig) -> bool {
    !uid.is_empty()
        && uid.bytes().all(|b| b.is_ascii_digit())
        && uid != cfg.bot_qq
        && !cfg.peer_bot_qq.contains(uid)
        && !cfg.blocked_bot_qq.contains(uid)
}
