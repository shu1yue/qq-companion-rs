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
