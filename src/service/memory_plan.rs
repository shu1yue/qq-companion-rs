use super::heuristics::{
    contains_banned_owner_label, contains_peer_bot_alias, contains_pii, is_invalid_non_alias_note,
    is_memory_meta_chatter,
};
use super::memory_guard::{
    is_blocked_note_fields, is_blocked_profile_fields, is_invalid_alias_note,
    is_peer_bot_misattributed_to_self, normalize_distilled_note_topic_key,
    normalize_summary_for_similarity, record_accepted_profile_in_place, sanitize_combined_aliases,
    scrub_cross_user_alias_claims_in_summary, split_alias_tokens, strip_impression_tail,
    NoteAliasGuard,
};
use super::memory_worker::{is_destructive_profile_wipe, is_near_duplicate_slang_note};
use super::BridgeService;
use crate::config::BridgeConfig;
use crate::store::{
    normalize_relation_node, DistillCommitPlan, MemoryNoteRecord, MemoryNoteWrite,
    MemoryProfileRecord, MemoryProfileWrite, MemoryRelationWrite, BOT_RELATION_NODE,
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
        explicit: bool,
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
            let old_profile = existing_profiles.iter().find(|ep| ep.user_id == uid);
            let old_aliases = old_profile.map(|ep| ep.aliases.as_str()).unwrap_or("");
            let old_summary = old_profile.map(|ep| ep.summary.as_str()).unwrap_or("");
            let note_guard = collect_note_alias_guard(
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
            if !explicit && is_destructive_profile_wipe(old_summary, &clean_summary) {
                warn!(
                    scope = %scope,
                    user_id = %uid,
                    old_chars = old_summary.chars().count(),
                    new_chars = clean_summary.chars().count(),
                    "常规增量蒸馏疑似遗漏既有长期档案直接覆写清空，已拦截防失忆"
                );
                continue;
            }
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

        let note_writes = self.plan_distilled_notes(
            scope,
            batch.notes,
            strict_owner_uid,
            explicit,
            &existing_notes,
            &dyn_peer_names,
            now_ts,
        );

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

    #[allow(clippy::too_many_arguments)]
    fn plan_distilled_notes(
        &self,
        scope: &str,
        notes: Vec<crate::vcp::DistilledNote>,
        strict_owner_uid: Option<&str>,
        explicit: bool,
        existing_notes: &[MemoryNoteRecord],
        dyn_peer_names: &[String],
        now_ts: i64,
    ) -> Vec<MemoryNoteWrite> {
        let mut note_writes: Vec<MemoryNoteWrite> = Vec::new();
        for n in notes {
            let clean_topic_key = normalize_distilled_note_topic_key(&n.topic_key, &n.content);
            if clean_topic_key.is_empty()
                || is_blocked_note_fields(&clean_topic_key, &n.content, &n.keywords)
                || is_invalid_alias_note(&clean_topic_key, &n.content, dyn_peer_names)
                || is_invalid_non_alias_note(
                    &clean_topic_key,
                    &n.content,
                    &n.keywords,
                    &self.cfg.peer_bot_qq,
                    &self.cfg.blocked_bot_qq,
                    dyn_peer_names,
                )
            {
                warn!(scope = %scope, topic_key = %n.topic_key, "记忆落盘护栏拦截不合规笔记");
                continue;
            }
            if strict_owner_uid.is_none()
                && !explicit
                && !is_allowed_auto_group_note_prefix(&clean_topic_key)
            {
                warn!(
                    scope = %scope,
                    topic_key = %clean_topic_key,
                    "群聊常规自动蒸馏仅放行黑话/群梗/称呼/约定/行程白名单前缀，已拦截一次性杂项笔记"
                );
                continue;
            }
            if !explicit && has_existing_alias_note(&clean_topic_key, existing_notes) {
                warn!(
                    scope = %scope,
                    topic_key = %clean_topic_key,
                    "常规自动蒸馏跳过覆写已有称呼定义，防止复读玩梗覆盖权威外号"
                );
                continue;
            }
            if strict_owner_uid.is_none()
                && !explicit
                && is_near_duplicate_slang_note(
                    &clean_topic_key,
                    &n.content,
                    &n.keywords,
                    existing_notes,
                    &note_writes,
                    now_ts,
                )
            {
                warn!(
                    scope = %scope,
                    topic_key = %clean_topic_key,
                    "常规自动蒸馏拦截跨前缀同义重复黑话/群梗笔记"
                );
                continue;
            }
            let importance = cap_auto_group_note_importance(
                strict_owner_uid.is_none() && !explicit,
                &clean_topic_key,
                &n.content,
                dyn_peer_names,
                n.importance,
            );
            note_writes.push(MemoryNoteWrite {
                topic_key: clean_topic_key,
                content: n.content,
                keywords: n.keywords,
                importance,
            });
        }
        note_writes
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

/// 群聊常规自动蒸馏（非显式“记住”托付）的正向笔记前缀白名单：
/// 只放行长期群级词典与真实共同计划，将一次性新闻/数码/AI工具/游戏攻略/八卦隔离在阶段胶囊层。
pub(super) fn is_allowed_auto_group_note_prefix(topic_key: &str) -> bool {
    let Some((prefix, body)) = topic_key.trim().split_once([':', '：']) else {
        return false;
    };
    if body.trim().is_empty() {
        return false;
    }
    matches!(prefix.trim(), "黑话" | "群梗" | "称呼" | "约定" | "行程")
}

fn extract_alias_note_term(topic_key: &str) -> Option<&str> {
    let trimmed = topic_key.trim();
    trimmed
        .strip_prefix("称呼:")
        .or_else(|| trimmed.strip_prefix("称呼："))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// 检查 `existing_notes` 中是否已存在同外号词的 `称呼:` 定义（兼容全半角冒号与大小写）。
pub(super) fn has_existing_alias_note(
    topic_key: &str,
    existing_notes: &[MemoryNoteRecord],
) -> bool {
    let Some(term) = extract_alias_note_term(topic_key) else {
        return false;
    };
    existing_notes.iter().any(|note| {
        extract_alias_note_term(&note.topic_key)
            .is_some_and(|existing_term| existing_term.eq_ignore_ascii_case(term))
    })
}

/// 跨表反查 `memory_notes` 中 `称呼:<外号>` 的明确归属：
/// - `claimed_by_others`：明确归属其他群友的外号（拦截其写入或滞留到当前群友档案）；
/// - `owned_by_self`：明确归属当前群友的外号（允许真主人从被误贴的旧档案中正常认领回来）。
pub(super) fn collect_note_alias_guard(
    target_uid: &str,
    own_display_name: &str,
    existing_profiles: &[MemoryProfileRecord],
    existing_notes: &[MemoryNoteRecord],
) -> NoteAliasGuard {
    let mut own_cues: Vec<String> = Vec::new();
    if !target_uid.trim().is_empty() {
        own_cues.push(target_uid.trim().to_ascii_lowercase());
    }
    let own_dn = own_display_name.trim().to_ascii_lowercase();
    if own_dn.chars().count() >= 2 {
        own_cues.push(own_dn);
    }
    let mut other_cues: Vec<String> = Vec::new();
    for p in existing_profiles {
        let is_self = p.user_id == target_uid;
        let dst = if is_self { &mut own_cues } else { &mut other_cues };
        let dn = p.display_name.trim().to_ascii_lowercase();
        if dn.chars().count() >= 2 {
            dst.push(dn);
        }
        if !is_self {
            for tok in split_alias_tokens(&p.aliases) {
                let low = tok.to_ascii_lowercase();
                if (!low.is_ascii() && low.chars().count() >= 2) || low.chars().count() >= 4 {
                    dst.push(low);
                }
            }
        }
    }
    let mut guard = NoteAliasGuard::default();
    for note in existing_notes {
        let Some(term) = note
            .topic_key
            .trim()
            .strip_prefix("称呼:")
            .or_else(|| note.topic_key.trim().strip_prefix("称呼："))
            .map(str::trim)
            .filter(|t| !t.is_empty())
        else {
            continue;
        };
        let content_low = note.content.to_ascii_lowercase();
        let mentions_self = own_cues.iter().any(|c| content_low.contains(c));
        let mentions_other = other_cues.iter().any(|c| content_low.contains(c));
        if mentions_other && !mentions_self {
            guard.claimed_by_others.push(term.to_ascii_lowercase());
        } else if mentions_self && !mentions_other {
            guard.owned_by_self.push(term.to_ascii_lowercase());
        }
    }
    guard
}

/// 检测蒸馏模型是否把其他群友的档案简介整段套模板串写到了当前群友头上：
/// 先剥离末尾通用“相处印象”段，再同时校验单向重合度与对称 Jaccard，防止正常共同爱好群友被误杀。
pub(super) fn is_cross_user_summary_bleed(
    candidate_summary: &str,
    target_uid: &str,
    existing_profiles: &[MemoryProfileRecord],
    batch_accepted: &[(String, String)],
) -> bool {
    let cand_norm = normalize_summary_for_similarity(strip_impression_tail(candidate_summary));
    if cand_norm.chars().count() < 24 {
        return false;
    }
    let cand_bg = char_bigrams(&cand_norm);
    if cand_bg.len() < 18 {
        return false;
    }
    let matches_other = |other_uid: &str, other_summary: &str| -> bool {
        if other_uid == target_uid {
            return false;
        }
        let other_norm = normalize_summary_for_similarity(strip_impression_tail(other_summary));
        if other_norm.chars().count() < 24 {
            return false;
        }
        let other_bg = char_bigrams(&other_norm);
        let min_len = cand_bg.len().min(other_bg.len());
        if min_len < 18 {
            return false;
        }
        let shared = cand_bg.intersection(&other_bg).count();
        let union = cand_bg.len() + other_bg.len() - shared;
        let containment = shared as f64 / min_len as f64;
        let jaccard = if union > 0 { shared as f64 / union as f64 } else { 0.0 };
        shared >= 18 && containment >= 0.62 && jaccard >= 0.42
    };
    existing_profiles
        .iter()
        .any(|p| matches_other(&p.user_id, &p.summary))
        || batch_accepted
            .iter()
            .any(|(uid, sum)| matches_other(uid, sum))
}

pub(super) fn char_bigrams(norm: &str) -> HashSet<(char, char)> {
    let chars: Vec<char> = norm.chars().collect();
    chars.windows(2).map(|w| (w[0], w[1])).collect()
}

/// 收集同作用域其他群友档案中长度 >= 8 的规范化具体细节分句（已剥离通用“相处印象”尾部），
/// 用于在落盘阶段拦截短句跨人串写。
pub(super) fn collect_other_profile_normalized_clauses(
    target_uid: &str,
    existing_profiles: &[MemoryProfileRecord],
) -> HashSet<String> {
    let mut clauses = HashSet::new();
    for p in existing_profiles {
        if p.user_id == target_uid {
            continue;
        }
        let head = strip_impression_tail(&p.summary);
        for raw_clause in head.split(['；', ';', '。']) {
            let norm = normalize_summary_for_similarity(raw_clause);
            if norm.chars().count() >= 8 {
                clauses.insert(norm);
            }
        }
    }
    clauses
}

/// 群聊常规自动蒸馏中，聚焦同行 AI 的短期玩梗/黑话硬封顶 `importance <= 3`，避免挤占永久 `Layer 1a` 预算。
fn cap_auto_group_note_importance(
    is_auto_group: bool,
    topic_key: &str,
    content: &str,
    peer_bot_names: &[String],
    importance: i64,
) -> i64 {
    if !is_auto_group || importance <= 3 {
        return importance;
    }
    let combined_low = format!("{topic_key} {content}").to_ascii_lowercase();
    if contains_peer_bot_alias(&combined_low, peer_bot_names) {
        3
    } else {
        importance
    }
}

#[cfg(test)]
mod tests {
    use super::cap_auto_group_note_importance;

    #[test]
    fn auto_group_peer_bot_notes_capped_at_importance_3() {
        let peers = vec!["BotB".to_string(), "grok".to_string()];
        assert_eq!(
            cap_auto_group_note_importance(
                true,
                "群梗:无敌BotB",
                "群友将BotB拟人化为动漫角色展开玩梗",
                &peers,
                4
            ),
            3
        );
        assert_eq!(
            cap_auto_group_note_importance(
                true,
                "黑话:旧昵称梗",
                "群友曾为Grok设定的旧昵称",
                &peers,
                5
            ),
            3
        );
        assert_eq!(
            cap_auto_group_note_importance(
                true,
                "黑话:战舰十周年",
                "群友调侃阿甲游玩战舰世界十周年",
                &peers,
                4
            ),
            4
        );
        assert_eq!(
            cap_auto_group_note_importance(
                false,
                "群梗:无敌BotB",
                "群友将BotB拟人化为动漫角色",
                &peers,
                4
            ),
            4
        );
    }
}
