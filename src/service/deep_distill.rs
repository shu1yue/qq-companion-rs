use super::heuristics::{format_peer_bot_transcript_line, is_invalid_non_alias_note};
use super::memory_guard::{
    is_blocked_note_fields, is_blocked_profile_fields, is_invalid_alias_note,
    normalize_summary_for_similarity, record_accepted_profile_in_place, sanitize_combined_aliases,
    sanitize_distilled_topic_key, scrub_cross_user_alias_claims_in_summary, split_alias_tokens,
    strip_impression_tail, NoteAliasGuard,
};
use super::memory_plan::{is_allowed_profile_uid, DistillScopeGuard};
use super::BridgeService;
use crate::models::Scene;
use crate::store::{
    DeepRedistillCommitPlan, MemoryNoteRecord, MemoryNoteWrite, MemoryProfileRecord,
    MemoryProfileWrite,
};
use crate::util::local_fixed_offset;
use chrono::TimeZone;
use std::collections::HashSet;
use tracing::{info, warn};

const DEEP_REDISTILL_MAX_NOTES: usize = 60;
const DEEP_REDISTILL_MAX_EPISODES: usize = 24;
const DEEP_REDISTILL_MAX_RECENT_MSGS: usize = 160;

impl BridgeService {
    /// 主人指令触发的「旗舰模型离线溯源深度重炼」：
    /// 拿当前全群档案 + 记忆笔记，对照近期阶段胶囊与原始群聊证据，
    /// 一次性反证清洗跨人外号串台、粘贴日志误归属、一次性流水账、词源脑补和同义分裂笔记。
    pub(super) fn spawn_deep_memory_redistill(
        &self,
        scope: String,
        group_id: Option<String>,
        reply_scene: Scene,
        reply_target: String,
    ) -> Result<(), String> {
        let Some(mut scope_guard) =
            DistillScopeGuard::acquire(&self.memory_distill_state, &scope, None)
        else {
            return Err(format!("作用域 {scope} 当前已有记忆提炼任务在途，请稍后再试。"));
        };
        let svc = self.clone();
        tokio::spawn(async move {
            let report = svc
                .run_deep_memory_redistill_inner(&scope, group_id.as_deref())
                .await;
            let handoff = scope_guard.take_pending_or_finish(false).err().flatten();
            drop(scope_guard);
            if let Some(req) = handoff {
                svc.dispatch_pending_explicit_distill(scope.clone(), req);
            }
            if let Err(err) = svc
                .ws_hub
                .send_text_message(reply_scene, &reply_target, &report, svc.ws_ack_timeout)
                .await
            {
                warn!(scope = %scope, error = %err, "发送深度记忆重炼汇报失败");
            }
        });
        Ok(())
    }

    async fn run_deep_memory_redistill_inner(&self, scope: &str, group_id: Option<&str>) -> String {
        let now_ts = self.now_ts();
        let profiles = self.store.list_memory_profiles(scope).unwrap_or_default();
        let notes = self.store.list_memory_notes(scope).unwrap_or_default();
        if profiles.is_empty() && notes.is_empty() {
            return format!("作用域 {scope} 暂无可重炼的人物档案或记忆笔记。");
        }

        let profiles_block = profiles
            .iter()
            .map(|p| {
                format!(
                    "- {}(QQ:{}) 外号:[{}] | {}",
                    p.display_name, p.user_id, p.aliases, p.summary
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let notes_block = notes
            .iter()
            .take(DEEP_REDISTILL_MAX_NOTES)
            .map(|n| {
                format!(
                    "- key={} | imp={} | kw=[{}] | {}",
                    n.topic_key, n.importance, n.keywords, n.content
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        let evidence_block = self.build_deep_redistill_evidence(scope, group_id, now_ts);
        let scene = if group_id.is_some() {
            Scene::Group
        } else {
            Scene::Private
        };
        let (batch, usage) = match self
            .vcp
            .deep_redistill_memories(scene, scope, &profiles_block, &notes_block, &evidence_block)
            .await
        {
            Ok(pair) => pair,
            Err(err) => {
                warn!(scope = %scope, error = %err, "旗舰深度记忆重炼失败");
                return format!("深度记忆重炼失败（{scope}）：{err}");
            }
        };
        let _ = self.store.record_distill_usage(&usage, now_ts);
        let (p_upd, n_upd, n_del) = match self.apply_deep_redistill_batch(
            scope, batch, &profiles, &notes, now_ts,
        ) {
            Ok(counts) => counts,
            Err(err) => {
                warn!(scope = %scope, error = %err, "旗舰深度记忆重炼原子事务提交失败，已完整回滚");
                return format!("深度记忆重炼写入失败并已回滚（{scope}）：{err}");
            }
        };
        if p_upd > 0 || n_upd > 0 || n_del > 0 {
            self.mark_static_memory_dirty(scope, true);
        }
        info!(
            scope = %scope,
            profiles_updated = p_upd,
            notes_updated = n_upd,
            notes_deleted = n_del,
            in_tokens = usage.input_tokens,
            out_tokens = usage.output_tokens,
            "旗舰深度记忆重炼完成"
        );
        format!(
            "深度记忆重炼完成（{scope}）：更新档案 {p_upd} 条、修正/合并笔记 {n_upd} 条、清理冗余/错误笔记 {n_del} 条（耗用 {:.1}k/{:.1}k tokens）。",
            usage.input_tokens as f64 / 1000.0,
            usage.output_tokens as f64 / 1000.0
        )
    }

    fn apply_deep_redistill_batch(
        &self,
        scope: &str,
        batch: crate::vcp::DeepRedistillBatch,
        profiles: &[MemoryProfileRecord],
        existing_notes: &[MemoryNoteRecord],
        now_ts: i64,
    ) -> Result<(usize, usize, usize), crate::store::StoreError> {
        let dyn_peer_names = self.resolve_dyn_peer_names(scope);
        let mut live_profiles = profiles.to_vec();
        let mut accepted_summaries: Vec<(String, String)> = Vec::new();
        let mut profile_writes: Vec<MemoryProfileWrite> = Vec::new();
        for p in batch.profiles {
            let uid = p.user_id.trim();
            if !is_allowed_profile_uid(uid, &self.cfg)
                || is_blocked_profile_fields(&p.display_name, &p.aliases, &p.summary)
                || is_cross_user_summary_bleed(&p.summary, uid, &live_profiles, &accepted_summaries)
            {
                continue;
            }
            let note_guard = collect_note_alias_guard(
                uid,
                &p.display_name,
                &live_profiles,
                existing_notes,
            );
            let safe_aliases = sanitize_combined_aliases(
                "",
                &p.aliases,
                uid,
                &p.display_name,
                &live_profiles,
                &self.cfg.bot_aliases,
                &dyn_peer_names,
                &note_guard,
            );
            let clean_summary = scrub_cross_user_alias_claims_in_summary(
                &p.summary,
                uid,
                &safe_aliases,
                &live_profiles,
                &self.cfg.bot_aliases,
                &dyn_peer_names,
                &note_guard.claimed_by_others,
            );
            if clean_summary.is_empty() {
                continue;
            }
            record_accepted_profile_in_place(
                &mut live_profiles,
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

        // 先全量校验新替代笔记，再校验删除键（绝不在替代笔记未通过护栏时提前删除旧记忆！）
        let mut replace_notes: Vec<MemoryNoteWrite> = Vec::new();
        let mut validated_kept_keys: HashSet<String> = HashSet::new();
        let mut rejected_replacements = 0usize;
        for n in batch.notes {
            let clean_key = sanitize_distilled_topic_key(&n.topic_key);
            if clean_key.is_empty()
                || n.content.trim().is_empty()
                || is_blocked_note_fields(&clean_key, &n.content, &n.keywords)
                || is_invalid_alias_note(&clean_key, &n.content, &dyn_peer_names)
                || is_invalid_non_alias_note(
                    &clean_key,
                    &n.content,
                    &n.keywords,
                    &self.cfg.peer_bot_qq,
                    &self.cfg.blocked_bot_qq,
                )
            {
                rejected_replacements += 1;
                warn!(scope = %scope, topic_key = %n.topic_key, "深度重炼替代笔记未通过校验，将保护被合并旧键防丢失");
                continue;
            }
            validated_kept_keys.insert(clean_key.clone());
            replace_notes.push(MemoryNoteWrite {
                topic_key: clean_key,
                content: n.content,
                keywords: n.keywords,
                importance: n.importance,
            });
        }

        let snapshot_notes: std::collections::HashMap<String, &MemoryNoteRecord> = existing_notes
            .iter()
            .map(|n| (sanitize_distilled_topic_key(&n.topic_key), n))
            .filter(|(k, _)| !k.is_empty())
            .collect();
        let mut delete_note_keys: Vec<String> = Vec::new();
        let mut seen_del: HashSet<String> = HashSet::new();
        for raw_del in batch.delete_note_keys {
            let del_key = sanitize_distilled_topic_key(&raw_del);
            if del_key.is_empty()
                || validated_kept_keys.contains(&del_key)
                || !seen_del.insert(del_key.clone())
            {
                continue;
            }
            let Some(orig_note) = snapshot_notes.get(&del_key) else {
                continue;
            };
            // 若同批存在未通过校验的替代笔记，仅放行“自身已违反护栏”的脏旧键删除，保留正常旧笔记防止合并丢失
            if rejected_replacements > 0 {
                let orig_invalid = is_blocked_note_fields(
                    &orig_note.topic_key,
                    &orig_note.content,
                    &orig_note.keywords,
                ) || is_invalid_alias_note(
                    &orig_note.topic_key,
                    &orig_note.content,
                    &dyn_peer_names,
                ) || is_invalid_non_alias_note(
                    &orig_note.topic_key,
                    &orig_note.content,
                    &orig_note.keywords,
                    &self.cfg.peer_bot_qq,
                    &self.cfg.blocked_bot_qq,
                );
                if !orig_invalid {
                    warn!(scope = %scope, topic_key = %orig_note.topic_key, "因替代笔记未通过校验，已跳过删除原正常旧笔记");
                    continue;
                }
            }
            delete_note_keys.push(orig_note.topic_key.clone());
        }

        let plan = DeepRedistillCommitPlan {
            profiles: profile_writes,
            replace_notes,
            delete_note_keys,
            now_ts,
        };
        let sum = self.store.commit_deep_redistill_atomic(scope, &plan)?;
        Ok((sum.profiles_updated, sum.notes_updated, sum.notes_deleted))
    }

    fn build_deep_redistill_evidence(
        &self,
        scope: &str,
        group_id: Option<&str>,
        now_ts: i64,
    ) -> String {
        let mut sections: Vec<String> = Vec::new();
        if let Ok(eps) = self.store.list_active_episodes_asc(
            scope,
            now_ts,
            72 * 3600,
            DEEP_REDISTILL_MAX_EPISODES,
            DEEP_REDISTILL_MAX_EPISODES,
        ) {
            if !eps.is_empty() {
                let offset = local_fixed_offset(self.cfg.timezone_offset_hours);
                let ep_lines = eps
                    .iter()
                    .map(|e| {
                        let t = offset
                            .timestamp_opt(e.end_ts, 0)
                            .single()
                            .map(|dt| dt.format("%m-%d %H:%M").to_string())
                            .unwrap_or_else(|| "--".to_string());
                        format!("- [{t}] {} (kw:{})", e.summary, e.keywords)
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                sections.push(format!("【近期阶段胶囊（72h内）】\n{ep_lines}"));
            }
        }
        if let Some(gid) = group_id {
            if let Ok(rows) = self
                .store
                .load_group_recent_messages(gid, DEEP_REDISTILL_MAX_RECENT_MSGS)
            {
                if !rows.is_empty() {
                    let bot_name = self.cfg.bot_primary_name();
                    let offset = local_fixed_offset(self.cfg.timezone_offset_hours);
                    let msg_lines = rows
                        .iter()
                        .filter(|r| r.is_bot_self || !self.cfg.blocked_bot_qq.contains(&r.sender_id))
                        .map(|r| {
                            let t = offset
                                .timestamp_opt(r.timestamp, 0)
                                .single()
                                .map(|dt| dt.format("%m-%d %H:%M").to_string())
                                .unwrap_or_else(|| "--".to_string());
                            if r.is_bot_self {
                                format!("[{t}] {bot_name}(我): {}", r.content)
                            } else if self.cfg.peer_bot_qq.contains(&r.sender_id) {
                                format_peer_bot_transcript_line(&t, &r.sender_name, &r.content, true)
                            } else {
                                format!("[{t}] {}(QQ:{}): {}", r.sender_name, r.sender_id, r.content)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    sections.push(format!("【最近原始群聊记录（核查证据）】\n{msg_lines}"));
                }
            }
        }
        sections.join("\n\n")
    }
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

fn char_bigrams(norm: &str) -> HashSet<(char, char)> {
    let chars: Vec<char> = norm.chars().collect();
    chars.windows(2).map(|w| (w[0], w[1])).collect()
}

/// 收集同作用域其他群友档案中长度 >= 8 的规范化具体细节分句（已剥离通用“相处印象”尾部），
/// 用于在落盘阶段精准拦截 8~20 字短句跨人串写（如把甲的具体生活习惯短句复制进乙的简介）。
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
