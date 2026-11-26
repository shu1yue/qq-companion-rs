use super::heuristics::{contains_banned_owner_label, contains_pii, is_memory_meta_chatter};
use super::memory_worker::{is_substantive_human_message, InflightScopeGuard};
use super::BridgeService;
use crate::models::Scene;
use crate::util::local_fixed_offset;
use chrono::TimeZone;
use tracing::{info, warn};

const MIN_SUBSTANTIVE_MSGS_FOR_EPISODE_FOLD: usize = 4;
const EPISODE_FOLD_GROUP_BATCH: usize = 50;
const EPISODE_FOLD_PRIVATE_BATCH: usize = 24;
const EPISODE_FOLD_MAX_CATCHUP_ITERS: usize = 4;

impl BridgeService {
    /// 热窗分块溢出自动折叠任务（独立 `episode_cursor_id` 驱动 + 有界追赶循环）：
    /// 1) 职责正交：只生成阶段记忆胶囊，绝不覆写永久人物档案；
    /// 2) 每轮重读 `window_start_id` 追赶至最新裁切边界（最多 4 批），消除在途撞锁漏折与故障积压黑洞；
    /// 3) 新胶囊落盘后置 `force_refresh = true`，确保私聊与群聊下一轮立即可见零失忆。
    pub(super) fn spawn_overflow_episode_fold(
        &self,
        scope: String,
        group_id: Option<String>,
        trim_upper_id: i64,
    ) {
        let Some(inflight_guard) = InflightScopeGuard::acquire(&self.episode_fold_inflight, &scope)
        else {
            return;
        };
        let svc = self.clone();
        tokio::spawn(async move {
            let _guard = inflight_guard;
            let bot_name = svc.cfg.bot_primary_name().to_string();
            for _iter in 0..EPISODE_FOLD_MAX_CATCHUP_ITERS {
                let ctx_state = svc.store.get_context_state(&scope).unwrap_or_default();
                let target_upper = trim_upper_id.max(ctx_state.window_start_id.saturating_sub(1));
                if target_upper <= ctx_state.episode_cursor_id {
                    break;
                }
                let now_ts = svc.now_ts();
                let Some((scene, transcript, start_ts, end_ts, max_id, substantive_cnt)) = svc
                    .load_overflow_transcript(
                        &scope,
                        group_id.as_deref(),
                        ctx_state.episode_cursor_id,
                        target_upper,
                        &bot_name,
                        now_ts,
                    )
                else {
                    break;
                };

                if substantive_cnt < MIN_SUBSTANTIVE_MSGS_FOR_EPISODE_FOLD {
                    if svc
                        .store
                        .append_memory_episode(&scope, start_ts, end_ts, max_id, "", "", now_ts)
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }

                match svc
                    .vcp
                    .fold_overflow_episode(scene, &scope, &bot_name, &transcript)
                    .await
                {
                    Ok((folded, usage)) => {
                        let _ = svc.store.record_distill_usage(&usage, now_ts);
                        let (ep_summary, ep_kw) = folded
                            .episode
                            .filter(|ep| {
                                let s = ep.summary.trim();
                                !s.is_empty()
                                    && !contains_pii(s)
                                    && !contains_pii(&ep.keywords)
                                    && !contains_banned_owner_label(s)
                                    && !contains_banned_owner_label(&ep.keywords)
                                    && !is_memory_meta_chatter(s)
                                    && !is_memory_meta_chatter(&ep.keywords)
                            })
                            .map(|ep| (ep.summary, ep.keywords))
                            .unwrap_or_default();
                        let inserted = match svc.store.append_memory_episode(
                            &scope,
                            start_ts,
                            end_ts,
                            max_id,
                            &ep_summary,
                            &ep_kw,
                            now_ts,
                        ) {
                            Ok(v) => v,
                            Err(err) => {
                                warn!(scope = %scope, error = %err, "写入阶段记忆胶囊失败，终止本轮追赶防重复调用");
                                break;
                            }
                        };
                        if inserted {
                            svc.mark_episodes_dirty(&scope);
                        }
                        info!(
                            scope = %scope,
                            episode_saved = inserted,
                            cursor_end_id = max_id,
                            in_tokens = usage.input_tokens,
                            out_tokens = usage.output_tokens,
                            "热窗溢出阶段记忆胶囊折叠落盘完成"
                        );
                    }
                    Err(err) => {
                        warn!(
                            scope = %scope,
                            trim_upper_id = target_upper,
                            error = %err,
                            "热窗溢出胶囊折叠失败，已保留 episode_cursor_id 待下次自动补折"
                        );
                        break;
                    }
                }
            }
        });
    }

    fn load_overflow_transcript(
        &self,
        scope: &str,
        group_id: Option<&str>,
        after_id: i64,
        up_to_id: i64,
        bot_name: &str,
        now_ts: i64,
    ) -> Option<(Scene, String, i64, i64, i64, usize)> {
        if let Some(gid) = group_id {
            let rows = self
                .store
                .list_group_messages_in_range(gid, after_id, up_to_id, EPISODE_FOLD_GROUP_BATCH)
                .unwrap_or_default();
            if rows.is_empty() {
                return None;
            }
            let s_ts = rows.first().map(|r| r.timestamp).unwrap_or(now_ts);
            let e_ts = rows.last().map(|r| r.timestamp).unwrap_or(now_ts);
            let m_id = rows.last().map(|r| r.id).unwrap_or(up_to_id);
            let sub = rows
                .iter()
                .filter(|r| {
                    r.is_bot_self
                        || is_substantive_human_message(&r.sender_id, false, &r.content, &self.cfg)
                })
                .count();
            let offset = local_fixed_offset(self.cfg.timezone_offset_hours);
            let text = rows
                .iter()
                .map(|r| {
                    let ts = offset
                        .timestamp_opt(r.timestamp, 0)
                        .single()
                        .map(|dt| dt.format("%H:%M:%S").to_string())
                        .unwrap_or_else(|| "--:--:--".to_string());
                    if r.is_bot_self {
                        format!("[{ts}] {bot_name}(我): {}", r.content)
                    } else {
                        format!("[{ts}] {}(QQ:{}): {}", r.sender_name, r.sender_id, r.content)
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            Some((Scene::Group, text, s_ts, e_ts, m_id, sub))
        } else {
            let turns = self
                .store
                .list_private_turns_in_range(scope, after_id, up_to_id, EPISODE_FOLD_PRIVATE_BATCH)
                .unwrap_or_default();
            if turns.is_empty() {
                return None;
            }
            let s_ts = turns.first().map(|t| t.created_ts).unwrap_or(now_ts);
            let e_ts = turns.last().map(|t| t.created_ts).unwrap_or(now_ts);
            let m_id = turns.last().map(|t| t.id).unwrap_or(up_to_id);
            let sub = turns.len();
            let text = turns
                .iter()
                .map(|t| {
                    if t.role == "user" {
                        format!("对方: {}", t.content)
                    } else {
                        format!("{bot_name}(我): {}", t.content)
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            Some((Scene::Private, text, s_ts, e_ts, m_id, sub))
        }
    }
}
