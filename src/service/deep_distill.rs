use super::heuristics::{contains_banned_owner_label, contains_pii, is_memory_meta_chatter};
use super::memory_guard::{
    is_cross_user_summary_bleed, sanitize_combined_aliases, sanitize_distilled_topic_key,
    scrub_cross_user_alias_claims_in_summary,
};
use super::memory_worker::{is_allowed_profile_uid, InflightScopeGuard};
use super::BridgeService;
use crate::models::Scene;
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
        let Some(inflight_guard) =
            InflightScopeGuard::acquire(&self.memory_distill_inflight, &scope)
        else {
            return Err(format!("作用域 {scope} 当前已有记忆提炼任务在途，请稍后再试。"));
        };
        let svc = self.clone();
        tokio::spawn(async move {
            let _guard = inflight_guard;
            let report = svc
                .run_deep_memory_redistill_inner(&scope, group_id.as_deref())
                .await;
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
        let (p_upd, n_upd, n_del) =
            self.apply_deep_redistill_batch(scope, batch, &profiles, now_ts);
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
        profiles: &[crate::store::MemoryProfileRecord],
        now_ts: i64,
    ) -> (usize, usize, usize) {
        let dyn_peer_names = self.resolve_dyn_peer_names(scope);
        let (mut p_upd, mut n_upd, mut n_del) = (0usize, 0usize, 0usize);
        let mut accepted_summaries: Vec<(String, String)> = Vec::new();
        for p in batch.profiles {
            let uid = p.user_id.trim();
            if !is_allowed_profile_uid(uid, &self.cfg)
                || contains_pii(&p.display_name)
                || contains_pii(&p.aliases)
                || contains_pii(&p.summary)
                || contains_banned_owner_label(&p.display_name)
                || contains_banned_owner_label(&p.aliases)
                || contains_banned_owner_label(&p.summary)
                || is_memory_meta_chatter(&p.aliases)
                || is_memory_meta_chatter(&p.summary)
                || is_cross_user_summary_bleed(&p.summary, uid, profiles, &accepted_summaries)
            {
                continue;
            }
            let safe_aliases = sanitize_combined_aliases(
                "",
                &p.aliases,
                uid,
                profiles,
                &self.cfg.bot_aliases,
                &dyn_peer_names,
            );
            let clean_summary = scrub_cross_user_alias_claims_in_summary(
                &p.summary,
                uid,
                &safe_aliases,
                profiles,
                &self.cfg.bot_aliases,
                &dyn_peer_names,
            );
            if clean_summary.is_empty() {
                continue;
            }
            if let Ok(true) = self.store.upsert_memory_profile_replacing_aliases(
                scope,
                uid,
                &p.display_name,
                &safe_aliases,
                &clean_summary,
                now_ts,
            ) {
                p_upd += 1;
                accepted_summaries.push((uid.to_string(), clean_summary));
            }
        }

        let kept_keys: HashSet<String> = batch
            .notes
            .iter()
            .map(|n| sanitize_distilled_topic_key(&n.topic_key))
            .filter(|k| !k.is_empty())
            .collect();
        for raw_del in batch.delete_note_keys {
            let del_key = sanitize_distilled_topic_key(&raw_del);
            if !del_key.is_empty()
                && !kept_keys.contains(&del_key)
                && self.store.delete_memory_note(scope, &del_key).unwrap_or(false)
            {
                n_del += 1;
            }
        }
        for n in batch.notes {
            let clean_key = sanitize_distilled_topic_key(&n.topic_key);
            if clean_key.is_empty()
                || contains_pii(&clean_key)
                || contains_pii(&n.content)
                || contains_pii(&n.keywords)
                || contains_banned_owner_label(&clean_key)
                || contains_banned_owner_label(&n.content)
                || contains_banned_owner_label(&n.keywords)
                || is_memory_meta_chatter(&clean_key)
                || is_memory_meta_chatter(&n.content)
            {
                continue;
            }
            let _ = self.store.delete_memory_note(scope, &clean_key);
            if let Ok((true, _)) = self.store.upsert_memory_note_with_effective_imp(
                scope,
                &clean_key,
                &n.content,
                &n.keywords,
                n.importance,
                now_ts,
            ) {
                n_upd += 1;
            }
        }
        (p_upd, n_upd, n_del)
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
                        .map(|r| {
                            let t = offset
                                .timestamp_opt(r.timestamp, 0)
                                .single()
                                .map(|dt| dt.format("%m-%d %H:%M").to_string())
                                .unwrap_or_else(|| "--".to_string());
                            if r.is_bot_self {
                                format!("[{t}] {bot_name}(我): {}", r.content)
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
