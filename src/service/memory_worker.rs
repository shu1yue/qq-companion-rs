use super::heuristics::{format_peer_bot_transcript_line, is_substantive_human_message};
use super::memory_plan::{DistillScopeGuard, PendingExplicitDistill};
use super::BridgeService;
use crate::models::Scene;
use crate::store::format_existing_profiles_for_distill_with_speakers;
use crate::util::local_fixed_offset;
use chrono::TimeZone;
use tracing::{info, warn};

const MIN_SUBSTANTIVE_HUMAN_MSGS_FOR_AUTO_DISTILL: usize = 12;
const PRIVATE_AUTO_DISTILL_TURNS: usize = 12;
const MIN_SUBSTANTIVE_PRIVATE_TURNS_FOR_AUTO_DISTILL: usize = 3;
const DISTILL_FETCH_BATCH_CAP: usize = 160;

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

    #[allow(clippy::too_many_arguments)]
    fn commit_distill_result(
        &self,
        scope: &str,
        label: &str,
        batch: crate::vcp::DistilledMemoryBatch,
        usage: &crate::models::VcpUsage,
        active_uids: &[String],
        strict_owner_uid: Option<&str>,
        fetched: usize,
        max_id: i64,
        consumed: usize,
        cur_explicit: bool,
        now_ts: i64,
    ) -> Option<usize> {
        let _ = self.store.record_distill_usage(usage, now_ts);
        let plan = self.build_distill_commit_plan(
            scope,
            batch,
            active_uids,
            strict_owner_uid,
            cur_explicit,
            max_id,
            consumed,
            now_ts,
        );
        match self.store.commit_distilled_batch_atomic(scope, &plan) {
            Ok(sum) => {
                if sum.static_changed
                    || (cur_explicit && (sum.profiles_saved > 0 || sum.notes_saved > 0))
                {
                    self.mark_static_memory_dirty(scope, cur_explicit);
                }
                info!(
                    scope = %scope, explicit = cur_explicit, fetched = fetched,
                    remaining = sum.remaining_pending, profiles = sum.profiles_saved,
                    notes = sum.notes_saved, relations = sum.relations_saved,
                    in_tokens = usage.input_tokens, out_tokens = usage.output_tokens,
                    "{label}落盘完成"
                );
                Some(sum.remaining_pending)
            }
            Err(err) => {
                let _ = self.store.touch_memory_distill_backoff(scope, now_ts);
                warn!(scope = %scope, error = %err, "{label}原子事务提交失败，已整批回滚并保留水位线");
                None
            }
        }
    }

    pub(super) fn dispatch_pending_explicit_distill(
        &self,
        scope: String,
        req: PendingExplicitDistill,
    ) {
        match req {
            PendingExplicitDistill::Group { group_id } => {
                self.spawn_group_memory_distill(scope, group_id, true);
            }
            PendingExplicitDistill::Private {
                owner_id,
                owner_name,
            } => {
                self.spawn_private_memory_distill(scope, owner_id, owner_name, true);
            }
        }
    }

    pub(super) fn spawn_group_memory_distill(
        &self,
        scope: String,
        group_id: String,
        explicit: bool,
    ) {
        let pending = explicit.then(|| PendingExplicitDistill::Group {
            group_id: group_id.clone(),
        });
        let Some(mut scope_guard) =
            DistillScopeGuard::acquire(&self.memory_distill_state, &scope, pending)
        else {
            return;
        };
        let svc = self.clone();
        tokio::spawn(async move {
            let mut cur_explicit = explicit;
            let mut handoff: Option<PendingExplicitDistill> = None;
            for pass in 0..3 {
                let state = svc.store.get_memory_distill_state(&scope).unwrap_or_default();
                let rows = svc
                    .store
                    .list_group_messages_after_id(&group_id, state.last_msg_id, DISTILL_FETCH_BATCH_CAP)
                    .unwrap_or_default();
                if rows.is_empty() {
                    if let Err(pending_req) = scope_guard.take_pending_or_finish(false) {
                        handoff = pending_req;
                    }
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

                let human_consumed = rows.iter().filter(|r| {
                    !r.is_bot_self && !svc.cfg.peer_bot_qq.contains(&r.sender_id) && !svc.cfg.blocked_bot_qq.contains(&r.sender_id)
                }).count();
                let remaining = if !cur_explicit && substantive_count < min_sub {
                    let rem = svc.store.advance_memory_distill_state_consumed(&scope, max_id, human_consumed, now_ts).unwrap_or(0);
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
                        Ok((batch, usage)) => match svc.commit_distill_result(
                            &scope, "后台群聊长期记忆提炼", batch, &usage,
                            &active_uids, None, rows.len(), max_id, human_consumed, cur_explicit, now_ts,
                        ) {
                            Some(rem) => rem,
                            None => {
                                handoff = scope_guard.take_pending_or_finish(false).err().flatten();
                                break;
                            }
                        },
                        Err(err) => {
                            let _ = svc.store.touch_memory_distill_backoff(&scope, now_ts);
                            warn!(
                                scope = %scope,
                                error = %err,
                                "后台长期记忆提炼失败，已保留水位线并启动退避冷却防止重试风暴"
                            );
                            if let Err(pending_req) = scope_guard.take_pending_or_finish(false) {
                                handoff = pending_req;
                            }
                            break;
                        }
                    }
                };
                let can_more_pass = pass + 1 < 3;
                if can_more_pass
                    && rows.len() >= DISTILL_FETCH_BATCH_CAP
                    && remaining >= svc.cfg.memory_distill_batch_size
                {
                    cur_explicit = false;
                    continue;
                }
                match scope_guard.take_pending_or_finish(can_more_pass) {
                    Ok(_) => {
                        cur_explicit = true;
                        continue;
                    }
                    Err(pending_req) => {
                        handoff = pending_req;
                        break;
                    }
                }
            }
            drop(scope_guard);
            if let Some(req) = handoff {
                svc.dispatch_pending_explicit_distill(scope, req);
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
        let pending = explicit.then(|| PendingExplicitDistill::Private {
            owner_id: owner_id.clone(),
            owner_name: owner_name.clone(),
        });
        let Some(mut scope_guard) =
            DistillScopeGuard::acquire(&self.memory_distill_state, &scope, pending)
        else {
            return;
        };
        let svc = self.clone();
        tokio::spawn(async move {
            let mut cur_explicit = explicit;
            let mut handoff: Option<PendingExplicitDistill> = None;
            for pass in 0..3 {
                let state = svc.store.get_memory_distill_state(&scope).unwrap_or_default();
                let turns = svc
                    .store
                    .list_private_turns_after_id(&scope, state.last_msg_id, DISTILL_FETCH_BATCH_CAP)
                    .unwrap_or_default();
                if turns.is_empty() {
                    if let Err(pending_req) = scope_guard.take_pending_or_finish(false) {
                        handoff = pending_req;
                    }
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
                        Ok((batch, usage)) => match svc.commit_distill_result(
                            &scope, "后台私聊长期记忆提炼", batch, &usage,
                            &active_uids, Some(&owner_id), turns.len(), max_id, consumed, cur_explicit, now_ts,
                        ) {
                            Some(rem) => rem,
                            None => {
                                handoff = scope_guard.take_pending_or_finish(false).err().flatten();
                                break;
                            }
                        },
                        Err(err) => {
                            let _ = svc.store.touch_memory_distill_backoff(&scope, now_ts);
                            warn!(
                                scope = %scope,
                                error = %err,
                                "后台私聊长期记忆提炼失败，已保留水位线并启动退避冷却"
                            );
                            if let Err(pending_req) = scope_guard.take_pending_or_finish(false) {
                                handoff = pending_req;
                            }
                            break;
                        }
                    }
                };
                let can_more_pass = pass + 1 < 3;
                if can_more_pass
                    && turns.len() >= DISTILL_FETCH_BATCH_CAP
                    && remaining >= PRIVATE_AUTO_DISTILL_TURNS
                {
                    cur_explicit = false;
                    continue;
                }
                match scope_guard.take_pending_or_finish(can_more_pass) {
                    Ok(_) => {
                        cur_explicit = true;
                        continue;
                    }
                    Err(pending_req) => {
                        handoff = pending_req;
                        break;
                    }
                }
            }
            drop(scope_guard);
            if let Some(req) = handoff {
                svc.dispatch_pending_explicit_distill(scope, req);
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

/// 拦截常规增量蒸馏遗漏旧档案、直接用单批聊天片段清空覆写长期人设的失忆写入（要求旧档案正文 >=60 字且留存率 <20%）。
pub(super) fn is_destructive_profile_wipe(old_summary: &str, new_summary: &str) -> bool {
    let old_norm = super::memory_guard::normalize_summary_for_similarity(
        super::memory_guard::strip_impression_tail(old_summary),
    );
    let new_norm = super::memory_guard::normalize_summary_for_similarity(
        super::memory_guard::strip_impression_tail(new_summary),
    );
    if old_norm.chars().count() < 60 || new_norm.is_empty() {
        return false;
    }
    let old_bg = super::memory_plan::char_bigrams(&old_norm);
    let new_bg = super::memory_plan::char_bigrams(&new_norm);
    if old_bg.is_empty() {
        return false;
    }
    (old_bg.intersection(&new_bg).count() as f64 / old_bg.len() as f64) < 0.20
}

fn slang_note_stem(topic_key: &str) -> Option<&str> {
    let (prefix, rest) = topic_key.trim().split_once([':', '：'])?;
    matches!(prefix.trim(), "黑话" | "群梗")
        .then_some(rest.trim())
        .filter(|s| !s.is_empty())
}

/// 拦截同作用域内跨前缀同义裂变的 `黑话:`/`群梗:` 重复笔记（如 24 小时内连建 `群梗:BotB唱歌` 与 `黑话:BotB朗诵`）。
pub(super) fn is_near_duplicate_slang_note(
    topic_key: &str,
    content: &str,
    keywords: &str,
    existing_notes: &[crate::store::MemoryNoteRecord],
    accepted_notes: &[crate::store::MemoryNoteWrite],
    now_ts: i64,
) -> bool {
    let Some(new_stem) = slang_note_stem(topic_key) else {
        return false;
    };
    let new_norm = super::memory_guard::normalize_summary_for_similarity(content);
    let new_bg = super::memory_plan::char_bigrams(&new_norm);
    let new_kws: std::collections::HashSet<String> = super::memory_guard::split_alias_tokens(keywords)
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| t.chars().count() >= 2)
        .collect();
    let new_head2: String = new_stem.chars().take(2).collect();
    let matches_other = |other_key: &str, other_content: &str, other_kws: &str, recent_24h: bool| {
        if other_key.eq_ignore_ascii_case(topic_key) {
            return false;
        }
        let Some(other_stem) = slang_note_stem(other_key) else {
            return false;
        };
        let other_norm = super::memory_guard::normalize_summary_for_similarity(other_content);
        if new_norm.chars().count() >= 16 && other_norm.chars().count() >= 16 {
            let other_bg = super::memory_plan::char_bigrams(&other_norm);
            let union = new_bg.union(&other_bg).count();
            if union > 0 && (new_bg.intersection(&other_bg).count() as f64 / union as f64) >= 0.50 {
                return true;
            }
        }
        if !recent_24h || new_head2.chars().count() < 2 {
            return false;
        }
        let other_head2: String = other_stem.chars().take(2).collect();
        if !new_head2.eq_ignore_ascii_case(&other_head2) {
            return false;
        }
        let shared_kws = super::memory_guard::split_alias_tokens(other_kws)
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| new_kws.contains(t))
            .count();
        shared_kws >= 2
    };
    existing_notes.iter().any(|e| {
        matches_other(
            &e.topic_key,
            &e.content,
            &e.keywords,
            now_ts.saturating_sub(e.updated_ts) <= 86400,
        )
    }) || accepted_notes
        .iter()
        .any(|a| matches_other(&a.topic_key, &a.content, &a.keywords, true))
}

#[cfg(test)]
mod tests {
    use super::{is_destructive_profile_wipe, is_near_duplicate_slang_note};
    use crate::store::MemoryNoteRecord;

    #[test]
    fn destructive_profile_wipe_blocks_amnesia_overwrite_but_allows_merges() {
        let old_profile = "群主，备战公考目标回老家；近期因硬拉受伤休整，仅做有氧；重度使用AI辅助工作；消费观大方，常请客送礼；沉迷手游及拼装模型；排位胜率低；生日1月29日；相处印象：爱折腾数码的群主";
        let wiped = "海战游戏欧服顶尖玩家，多艘主力舰排名前二十；坚持单野作战且胜率极高，厌恶潜艇航母；相处印象：游戏实力极强的高手";
        assert!(is_destructive_profile_wipe(old_profile, wiped));

        let merged = "群主，备战公考目标回老家；近期因硬拉受伤休整，仅做有氧；消费观大方常请客；生日1月29日；海战游戏欧服顶尖玩家；相处印象：爱折腾数码的群主";
        assert!(!is_destructive_profile_wipe(old_profile, merged));

        assert!(!is_destructive_profile_wipe("爱打游戏，相处印象：活跃群友", wiped));
    }

    #[test]
    fn near_duplicate_slang_note_blocks_cross_prefix_clones_within_24h() {
        let existing = vec![MemoryNoteRecord {
            scope: "group_1".to_string(),
            topic_key: "群梗:BotB唱歌".to_string(),
            content: "群友共识BotB语音合成效果极差，仅适合朗诵，严禁点歌".to_string(),
            keywords: "BotB,唱歌,语音,朗诵".to_string(),
            importance: 3,
            updated_ts: 1_800_000_000,
        }];
        assert!(is_near_duplicate_slang_note(
            "黑话:BotB朗诵",
            "群友共识BotB语音功能仅为TTS念白，不具备歌唱能力，被戏称为诗朗诵",
            "BotB,朗诵,TTS,精神攻击",
            &existing,
            &[],
            1_800_018_000
        ));
        assert!(!is_near_duplicate_slang_note(
            "群梗:BotB唱歌",
            "群友共识BotB语音合成效果极差，仅适合朗诵",
            "BotB,唱歌,朗诵",
            &existing,
            &[],
            1_800_018_000
        ));
        assert!(!is_near_duplicate_slang_note(
            "黑话:猫粮梗",
            "群友为BotB起的新外号，源自索要罐头猫粮",
            "猫粮梗,BotB,罐头",
            &existing,
            &[],
            1_800_018_000
        ));
    }
}
