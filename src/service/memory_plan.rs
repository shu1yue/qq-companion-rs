use super::heuristics::{
    contains_banned_owner_label, contains_pii, is_invalid_non_alias_note, is_memory_meta_chatter,
};
use super::memory_guard::{
    is_blocked_note_fields, is_blocked_profile_fields, is_cross_user_summary_bleed,
    is_invalid_alias_note, is_peer_bot_misattributed_to_self, normalize_distilled_note_topic_key,
    record_accepted_profile_in_place, sanitize_combined_aliases,
    scrub_cross_user_alias_claims_in_summary,
};
use super::BridgeService;
use crate::config::BridgeConfig;
use crate::store::{
    normalize_relation_node, DistillCommitPlan, MemoryNoteWrite, MemoryProfileRecord,
    MemoryProfileWrite, MemoryRelationWrite, BOT_RELATION_NODE,
};
use crate::util::lock_unpoisoned;
use crate::vcp::DistilledMemoryBatch;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tracing::warn;

#[derive(Clone)]
pub(super) enum PendingExplicitDistill {
    Group { group_id: String },
    Private { owner_id: String, owner_name: String },
}

#[derive(Default)]
pub(super) struct DistillScopeState {
    pub(super) running: bool,
    pub(super) pending_explicit: Option<PendingExplicitDistill>,
}

/// 单锁作用域记忆提炼守卫：将“在途标志 + 显式托付待补跑队列”合二为一，
/// 彻底消除检查 pending 与释放 inflight 之间的漏唤醒竞态，并在退出时自动接力重炼期间到达的显式托付。
pub(super) struct DistillScopeGuard {
    map: Arc<Mutex<HashMap<String, DistillScopeState>>>,
    scope: String,
    released: bool,
}

impl DistillScopeGuard {
    pub(super) fn acquire(
        map: &Arc<Mutex<HashMap<String, DistillScopeState>>>,
        scope: &str,
        pending_if_busy: Option<PendingExplicitDistill>,
    ) -> Option<Self> {
        let mut guard = lock_unpoisoned(map);
        let st = guard.entry(scope.to_string()).or_default();
        if st.running {
            if let Some(req) = pending_if_busy {
                st.pending_explicit = Some(req);
            }
            return None;
        }
        st.running = true;
        Some(Self {
            map: map.clone(),
            scope: scope.to_string(),
            released: false,
        })
    }

    /// 原子检查当前作用域是否有待处理的显式托付：
    /// - 若有且允许继续原地循环（`allow_continue == true`），取走任务并返回 `Ok(req)`，继续持有 `running=true`；
    /// - 否则在同一把短锁内释放 `running=false`，并把可能残余的 `pending_explicit` 交还给调用方重新派发。
    pub(super) fn take_pending_or_finish(
        &mut self,
        allow_continue: bool,
    ) -> Result<PendingExplicitDistill, Option<PendingExplicitDistill>> {
        let mut guard = lock_unpoisoned(&self.map);
        if allow_continue {
            if let Some(req) = guard
                .get_mut(&self.scope)
                .and_then(|st| st.pending_explicit.take())
            {
                return Ok(req);
            }
        }
        let handoff = guard
            .get_mut(&self.scope)
            .and_then(|st| st.pending_explicit.take());
        guard.remove(&self.scope);
        self.released = true;
        Err(handoff)
    }
}

impl Drop for DistillScopeGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let mut guard = lock_unpoisoned(&self.map);
        if let Some(st) = guard.get_mut(&self.scope) {
            st.running = false;
            if st.pending_explicit.is_none() {
                guard.remove(&self.scope);
            }
        }
    }
}

/// RAII 作用域在途守卫（供胶囊折叠等无显式补跑队列的后台任务复用）。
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
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_distill_commit_plan(
        &self,
        scope: &str,
        batch: DistilledMemoryBatch,
        active_uids: &[String],
        strict_owner_uid: Option<&str>,
        new_last_msg_id: i64,
        consumed_count: usize,
        now_ts: i64,
    ) -> DistillCommitPlan {
        let mut existing_profiles = self.store.list_memory_profiles(scope).unwrap_or_default();
        let existing_notes = self.store.list_memory_notes(scope).unwrap_or_default();
        let dyn_peer_names = self.resolve_dyn_peer_names(scope);
        let active_set: HashSet<&str> = active_uids.iter().map(String::as_str).collect();
        let uid_verifiable = |uid: &str, profiles: &[MemoryProfileRecord]| -> bool {
            if let Some(owner) = strict_owner_uid {
                uid == owner
            } else {
                active_set.contains(uid) || profiles.iter().any(|ep| ep.user_id == uid)
            }
        };

        let mut profile_writes: Vec<MemoryProfileWrite> = Vec::new();
        let mut accepted_summaries: Vec<(String, String)> = Vec::new();
        for p in batch.profiles {
            let uid = p.user_id.trim();
            if !is_allowed_profile_uid(uid, &self.cfg)
                || !uid_verifiable(uid, &existing_profiles)
                || is_blocked_profile_fields(&p.display_name, &p.aliases, &p.summary)
            {
                warn!(scope = %scope, user_id = %uid, "记忆落盘护栏拦截不合规或非本批发言人档案");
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
            record_accepted_profile_in_place(
                &mut existing_profiles,
                scope,
                uid,
                &p.display_name,
                &safe_aliases,
                &clean_summary,
                now_ts,
            );
            accepted_summaries.push((uid.to_string(), clean_summary.clone()));
            profile_writes.push(MemoryProfileWrite {
                user_id: uid.to_string(),
                display_name: p.display_name,
                aliases: safe_aliases,
                summary: clean_summary,
                replace_aliases: true,
            });
        }

        let mut note_writes: Vec<MemoryNoteWrite> = Vec::new();
        for n in batch.notes {
            let clean_topic_key = normalize_distilled_note_topic_key(&n.topic_key, &n.content);
            if clean_topic_key.is_empty()
                || is_blocked_note_fields(&clean_topic_key, &n.content, &n.keywords)
                || is_invalid_alias_note(&clean_topic_key, &n.content, &dyn_peer_names)
                || is_invalid_non_alias_note(
                    &clean_topic_key,
                    &n.content,
                    &n.keywords,
                    &self.cfg.peer_bot_qq,
                    &self.cfg.blocked_bot_qq,
                )
            {
                warn!(scope = %scope, topic_key = %n.topic_key, "记忆落盘护栏拦截不合规笔记");
                continue;
            }
            note_writes.push(MemoryNoteWrite {
                topic_key: clean_topic_key,
                content: n.content,
                keywords: n.keywords,
                importance: n.importance,
            });
        }

        let relation_writes = self.plan_distilled_relations(
            scope,
            batch.relations,
            &active_set,
            strict_owner_uid,
            &existing_profiles,
            &dyn_peer_names,
        );

        DistillCommitPlan {
            profiles: profile_writes,
            notes: note_writes,
            relations: relation_writes,
            new_last_msg_id,
            consumed_count,
            now_ts,
        }
    }

    fn plan_distilled_relations(
        &self,
        scope: &str,
        relations: Vec<crate::vcp::DistilledRelation>,
        active_set: &HashSet<&str>,
        strict_owner_uid: Option<&str>,
        existing_profiles: &[MemoryProfileRecord],
        dyn_peer_names: &[String],
    ) -> Vec<MemoryRelationWrite> {
        let mut out: Vec<MemoryRelationWrite> = Vec::new();
        for rel in relations.into_iter().take(6) {
            let (Some(na), Some(nb)) = (
                normalize_relation_node(&rel.from_id, &self.cfg.bot_qq, &self.cfg.bot_aliases),
                normalize_relation_node(&rel.to_id, &self.cfg.bot_qq, &self.cfg.bot_aliases),
            ) else {
                continue;
            };
            let ok_node = |n: &str| {
                n == BOT_RELATION_NODE
                    || (is_allowed_profile_uid(n, &self.cfg)
                        && strict_owner_uid.map_or_else(
                            || active_set.contains(n) || existing_profiles.iter().any(|ep| ep.user_id == n),
                            |owner| n == owner,
                        ))
            };
            if !ok_node(&na)
                || !ok_node(&nb)
                || na == nb
                || contains_pii(&rel.note)
                || contains_banned_owner_label(&rel.note)
                || is_memory_meta_chatter(&rel.note)
                || is_memory_meta_chatter(&rel.contract)
            {
                continue;
            }
            if (na == BOT_RELATION_NODE || nb == BOT_RELATION_NODE)
                && is_peer_bot_misattributed_to_self(
                    &rel.note,
                    &self.cfg.bot_aliases,
                    dyn_peer_names,
                )
            {
                warn!(scope = %scope, from = %na, to = %nb, note = %rel.note, "关系落盘护栏拦截同行 Bot 误归属至 BOT 边");
                continue;
            }
            out.push(MemoryRelationWrite {
                node_a: na,
                node_b: nb,
                target_strength: rel.strength,
                target_warmth: rel.warmth,
                target_dominance: rel.dominance,
                contract: rel.contract,
                note: rel.note,
            });
        }
        out
    }
}

pub(super) fn is_allowed_profile_uid(uid: &str, cfg: &BridgeConfig) -> bool {
    !uid.is_empty()
        && uid.bytes().all(|b| b.is_ascii_digit())
        && uid != cfg.bot_qq
        && !cfg.peer_bot_qq.contains(uid)
        && !cfg.blocked_bot_qq.contains(uid)
}
