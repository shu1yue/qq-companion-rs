use super::heuristics::{
    contains_banned_owner_label, contains_pii, format_peer_bot_transcript_line,
    is_memory_meta_chatter, is_substantive_human_message,
};
use super::memory_guard::{
    split_alias_tokens, PEER_BOT_RESERVED_ALIASES, SELF_BOT_RESERVED_ALIASES,
};
use super::memory_plan::InflightScopeGuard;
use super::BridgeService;
use crate::models::Scene;
use crate::util::local_fixed_offset;
use chrono::TimeZone;
use std::collections::{HashMap, HashSet};
use tracing::{info, warn};

const EPISODE_STOPWORD_KEYWORDS: &[&str] = &[
    "聊天", "闲聊", "调侃", "吐槽", "群友", "图片", "疑惑", "玩梗", "讨论", "互动", "表情包",
    "技术讨论", "日常闲聊", "群聊互动",
];
const EPISODE_OPS_NOISE_KEYWORDS: &[&str] = &[
    "token", "缓存", "ttl", "缓存命中率", "记忆蒸馏", "蒸馏", "bot架构", "提示词", "prompt",
    "碳消耗", "kv缓存", "api账单", "api成本", "api开销", "反代", "思维链", "隐式缓存",
    "显式缓存", "bridge层", "system prompt",
];
const MAX_EPISODE_KEYWORDS: usize = 8;
const MAX_EPISODE_PERSON_KEYWORDS: usize = 2;

const MIN_SUBSTANTIVE_MSGS_FOR_EPISODE_FOLD: usize = 4;
const MIN_SUBSTANTIVE_MSGS_NO_BOT_GROUP_FOLD: usize = 8;
const EPISODE_FOLD_GROUP_BATCH: usize = 72;
const EPISODE_FOLD_GROUP_BATCH_MAX: usize = 180;
const EPISODE_FOLD_MIN_GROUP_TAIL: usize = 20;
const EPISODE_FOLD_MIN_GROUP_SPAN_SECS: i64 = 600;
const EPISODE_FOLD_PRIVATE_BATCH: usize = 24;
const EPISODE_FOLD_MAX_CATCHUP_ITERS: usize = 4;

struct OverflowTranscript {
    scene: Scene,
    transcript: String,
    start_ts: i64,
    end_ts: i64,
    max_id: i64,
    substantive_cnt: usize,
    bot_participated: bool,
    group_stride: usize,
}

impl BridgeService {
    /// 热窗分块溢出自动折叠任务（独立 `episode_cursor_id` 驱动 + 有界追赶循环）：
    /// 1) 职责正交：只生成阶段记忆胶囊，绝不覆写永久人物档案；
    /// 2) 每轮重读 `window_start_id` 追赶至最新裁切边界（最多 4 批），消除在途撞锁漏折与故障积压黑洞；
    /// 3) 整个追赶循环结束后仅置一次 `Layer 1b` 脏标记，避免裁切前+多批落盘重复击穿前缀缓存。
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
            let mut any_inserted = false;
            for _iter in 0..EPISODE_FOLD_MAX_CATCHUP_ITERS {
                let ctx_state = svc.store.get_context_state(&scope).unwrap_or_default();
                let target_upper = trim_upper_id.max(ctx_state.window_start_id.saturating_sub(1));
                if target_upper <= ctx_state.episode_cursor_id {
                    break;
                }
                let now_ts = svc.now_ts();
                let Some(batch) = svc.load_overflow_transcript(
                    &scope,
                    group_id.as_deref(),
                    ctx_state.episode_cursor_id,
                    target_upper,
                    &bot_name,
                    now_ts,
                ) else {
                    break;
                };

                let min_substantive = if batch.scene == Scene::Group
                    && !batch.bot_participated
                    && batch.group_stride >= 20
                {
                    MIN_SUBSTANTIVE_MSGS_NO_BOT_GROUP_FOLD
                } else {
                    MIN_SUBSTANTIVE_MSGS_FOR_EPISODE_FOLD
                };
                if batch.substantive_cnt < min_substantive {
                    if svc
                        .store
                        .append_memory_episode(
                            &scope,
                            batch.start_ts,
                            batch.end_ts,
                            batch.max_id,
                            "",
                            "",
                            now_ts,
                        )
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }

                let prev_ep_kw = svc.store.latest_episode_keywords(&scope);
                match svc
                    .vcp
                    .fold_overflow_episode(
                        batch.scene,
                        &scope,
                        &bot_name,
                        &batch.transcript,
                        prev_ep_kw.as_deref(),
                    )
                    .await
                {
                    Ok((folded, usage)) => {
                        let _ = svc.store.record_distill_usage(&usage, now_ts);
                        let dyn_peer_names = svc.resolve_dyn_peer_names(&scope);
                        let known_human_names: HashSet<String> = svc
                            .store
                            .list_memory_profiles(&scope)
                            .unwrap_or_default()
                            .into_iter()
                            .flat_map(|p| {
                                let mut names = vec![p.display_name];
                                names.extend(split_alias_tokens(&p.aliases).map(str::to_string));
                                names
                            })
                            .map(|n| n.trim().to_ascii_lowercase())
                            .filter(|n| !n.is_empty())
                            .collect();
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
                            .map(|ep| {
                                let sanitized_kw = sanitize_episode_keywords(
                                    &ep.keywords,
                                    &bot_name,
                                    &svc.cfg.bot_aliases,
                                    &dyn_peer_names,
                                );
                                (
                                    sanitize_episode_summary(&ep.summary, &bot_name),
                                    cap_episode_person_keywords(&sanitized_kw, &known_human_names),
                                )
                            })
                            .unwrap_or_default();
                        let inserted = match svc.store.append_memory_episode(
                            &scope,
                            batch.start_ts,
                            batch.end_ts,
                            batch.max_id,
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
                            any_inserted = true;
                        }
                        info!(
                            scope = %scope,
                            episode_saved = inserted,
                            cursor_end_id = batch.max_id,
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
            if any_inserted || (group_id.is_some() && svc.cfg.bot_self_memory_max > 0) {
                svc.mark_episodes_dirty(&scope);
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
    ) -> Option<OverflowTranscript> {
        if let Some(gid) = group_id {
            let stride = self
                .cfg
                .group_window_max
                .saturating_sub(self.cfg.group_window_min)
                .saturating_add(1);
            let batch_cap = if stride >= 20 {
                stride
                    .saturating_mul(2)
                    .clamp(EPISODE_FOLD_GROUP_BATCH, EPISODE_FOLD_GROUP_BATCH_MAX)
            } else {
                stride.clamp(EPISODE_FOLD_GROUP_BATCH, EPISODE_FOLD_GROUP_BATCH_MAX)
            };
            let rows = self
                .store
                .list_group_messages_in_range(gid, after_id, up_to_id, batch_cap)
                .unwrap_or_default();
            if rows.is_empty() {
                return None;
            }
            // 防止追赶边界残余几条尾巴（<20 条）被单独折成孤儿碎片胶囊：暂留游标待下次热窗裁切一并折叠
            if stride >= 20 && rows.len() < EPISODE_FOLD_MIN_GROUP_TAIL {
                return None;
            }
            let s_ts = rows.first().map(|r| r.timestamp).unwrap_or(now_ts);
            let e_ts = rows.last().map(|r| r.timestamp).unwrap_or(now_ts);
            // 高峰刷屏防碎片：不足 10 分钟且未满合并上限、且群聊仍在活跃进行中时延后一波合并折叠，防 Layer 1b 高频刷脏
            if should_defer_rapid_group_fold(
                stride,
                rows.len(),
                batch_cap,
                e_ts.saturating_sub(s_ts),
                now_ts.saturating_sub(e_ts),
                up_to_id.saturating_sub(after_id),
            ) {
                return None;
            }
            let m_id = rows.last().map(|r| r.id).unwrap_or(up_to_id);
            let bot_participated = rows.iter().any(|r| r.is_bot_self);
            let sub = rows
                .iter()
                .filter(|r| {
                    r.is_bot_self
                        || is_substantive_human_message(&r.sender_id, false, &r.content, &self.cfg)
                })
                .count();
            let offset = local_fixed_offset(self.cfg.timezone_offset_hours);
            let primary_aliases: HashMap<String, String> = self
                .store
                .list_memory_profiles(scope)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|p| {
                    let first = split_alias_tokens(&p.aliases).next()?;
                    Some((p.user_id, first.to_string()))
                })
                .collect();
            let text = rows
                .iter()
                .filter(|r| r.is_bot_self || !self.cfg.blocked_bot_qq.contains(&r.sender_id))
                .map(|r| {
                    let ts = offset
                        .timestamp_opt(r.timestamp, 0)
                        .single()
                        .map(|dt| dt.format("%H:%M:%S").to_string())
                        .unwrap_or_else(|| "--:--:--".to_string());
                    if r.is_bot_self {
                        format!("[{ts}] {bot_name}(我): {}", r.content)
                    } else if self.cfg.peer_bot_qq.contains(&r.sender_id) {
                        format_peer_bot_transcript_line(&ts, &r.sender_name, &r.content, false)
                    } else if let Some(alias) = primary_aliases
                        .get(&r.sender_id)
                        .filter(|a| !r.sender_name.contains(a.as_str()))
                    {
                        format!(
                            "[{ts}] {}[常称:{alias}](QQ:{}): {}",
                            r.sender_name, r.sender_id, r.content
                        )
                    } else {
                        format!("[{ts}] {}(QQ:{}): {}", r.sender_name, r.sender_id, r.content)
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            Some(OverflowTranscript {
                scene: Scene::Group,
                transcript: text,
                start_ts: s_ts,
                end_ts: e_ts,
                max_id: m_id,
                substantive_cnt: sub,
                bot_participated,
                group_stride: stride,
            })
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
            Some(OverflowTranscript {
                scene: Scene::Private,
                transcript: text,
                start_ts: s_ts,
                end_ts: e_ts,
                max_id: m_id,
                substantive_cnt: sub,
                bot_participated: true,
                group_stride: 0,
            })
        }
    }
}

/// 规范化阶段胶囊摘要：
/// 1) 去除 `{bot_name}(我)` 第一人称括号混写，统一称呼 `{bot_name}`；
/// 2) 剥离提示词泄漏的元注释分句（如“未涉及其他模型言论”“小星未发言”“无其他AI参与”）。
pub(super) fn sanitize_episode_summary(summary: &str, bot_name: &str) -> String {
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let bot = bot_name.trim();
    let mut text = if bot.is_empty() {
        trimmed.to_string()
    } else {
        trimmed
            .replace(&format!("{bot}(我)"), bot)
            .replace(&format!("{bot}（我）"), bot)
    };
    text = strip_parenthetical_episode_meta(&text, bot);

    let ends_with_period = text.trim_end().ends_with('。');
    let mut clean_sentences: Vec<String> = Vec::new();
    for raw_sent in text.split(['。', '；', ';']) {
        let sent = raw_sent.trim();
        if sent.is_empty() {
            continue;
        }
        let clean_clauses: Vec<&str> = sent
            .split(['，', ','])
            .map(str::trim)
            .filter(|c| !c.is_empty() && !is_episode_meta_comment_clause(c, bot))
            .collect();
        if !clean_clauses.is_empty() {
            clean_sentences.push(clean_clauses.join("，"));
        }
    }
    let mut out = clean_sentences.join("。");
    if ends_with_period && !out.is_empty() && !out.ends_with(['。', '！', '？', '!', '?']) {
        out.push('。');
    }
    out
}

fn strip_parenthetical_episode_meta(text: &str, bot_name: &str) -> String {
    let mut s = text.to_string();
    for (open, close) in [('（', '）'), ('(', ')')] {
        let mut cursor = 0usize;
        while let Some(rel_start) = s[cursor..].find(open) {
            let start = cursor + rel_start;
            let after_open = start + open.len_utf8();
            let Some(rel_end) = s[after_open..].find(close) else {
                break;
            };
            let end = after_open + rel_end;
            let inner = &s[after_open..end];
            if is_episode_meta_comment_clause(inner, bot_name) {
                s.replace_range(start..end + close.len_utf8(), "");
                cursor = start;
            } else {
                cursor = end + close.len_utf8();
            }
        }
    }
    s
}

fn is_episode_meta_comment_clause(clause: &str, bot_name: &str) -> bool {
    let clean = clause
        .trim()
        .trim_matches(|c| matches!(c, '(' | ')' | '（' | '）' | ' ' | '，' | ',' | '。' | '；' | ';'))
        .trim_start_matches(['且', '并', '而', '但'])
        .trim();
    if clean.is_empty() {
        return false;
    }
    let low = clean.to_ascii_lowercase();
    if clean.chars().count() <= 24
        && [
            "未涉及其他模型",
            "未涉及其他ai",
            "未涉及同行ai",
            "未出现其他模型",
            "未出现其他ai",
            "无其他模型参与",
            "无其他ai参与",
        ]
        .iter()
        .any(|k| low.contains(k))
    {
        return true;
    }
    let bn = bot_name.trim().to_ascii_lowercase();
    let bot_silent_tags = [
        "全程未发言",
        "全程无发言",
        "本段未发言",
        "本段无发言",
        "期间未发言",
        "未参与讨论",
        "未参与此段讨论",
        "未参与本段讨论",
    ];
    if bot_silent_tags.contains(&low.as_str()) {
        return true;
    }
    if !bn.is_empty() {
        if low == format!("全程无{bn}发言")
            || low == format!("本段无{bn}发言")
            || low == format!("期间无{bn}发言")
            || low == format!("无{bn}发言")
            || low == format!("全程无{bn}参与")
        {
            return true;
        }
        if let Some(rest) = low.strip_prefix(&bn) {
            let r = rest.trim();
            return matches!(
                r,
                "未发言"
                    | "全程未发言"
                    | "本段未发言"
                    | "期间未发言"
                    | "未回复"
                    | "未参与"
                    | "未参与讨论"
                    | "未参与此段讨论"
                    | "未参与本段讨论"
                    | "未插话"
            );
        }
    }
    false
}

/// 去重并净化阶段胶囊关键词：去重、剔除机器人自身与同行 Bot 别名及运维开发杂词；
/// 剩余有效实体词 >= 3 个时顺手滤掉过泛水词，并最多保留 8 个词。
pub(super) fn sanitize_episode_keywords(
    raw: &str,
    bot_name: &str,
    bot_aliases: &[String],
    peer_bot_names: &[String],
) -> String {
    let mut banned: HashSet<String> = SELF_BOT_RESERVED_ALIASES
        .iter()
        .chain(PEER_BOT_RESERVED_ALIASES.iter())
        .map(|s| s.to_ascii_lowercase())
        .collect();
    if !bot_name.trim().is_empty() {
        banned.insert(bot_name.trim().to_ascii_lowercase());
    }
    for a in bot_aliases.iter().chain(peer_bot_names.iter()) {
        let low = a.trim().to_ascii_lowercase();
        if !low.is_empty() {
            banned.insert(low);
        }
    }
    let mut deduped: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for tok in split_alias_tokens(raw) {
        let cleaned_tok = strip_peer_ai_keyword_prefix(tok);
        if cleaned_tok.is_empty() {
            continue;
        }
        let low = cleaned_tok.to_ascii_lowercase();
        let is_ops_noise = EPISODE_OPS_NOISE_KEYWORDS.iter().any(|k| low.contains(k));
        if low == "同行ai" || banned.contains(&low) || is_ops_noise || !seen.insert(low) {
            continue;
        }
        deduped.push(cleaned_tok.to_string());
    }
    let substantive: Vec<String> = deduped
        .iter()
        .filter(|t| !EPISODE_STOPWORD_KEYWORDS.contains(&t.as_str()))
        .cloned()
        .collect();
    let mut out = if substantive.len() >= 3 {
        substantive
    } else {
        deduped
    };
    out.truncate(MAX_EPISODE_KEYWORDS);
    out.join(",")
}

fn strip_peer_ai_keyword_prefix(tok: &str) -> &str {
    let mut cleaned = tok.trim();
    for prefix in ["同行AI", "同行ai", "同行Ai", "同行aI"] {
        if let Some(rest) = cleaned.strip_prefix(prefix) {
            cleaned = rest.trim();
            break;
        }
    }
    cleaned.trim_matches(|c: char| {
        c.is_whitespace() || matches!(c, ':' | '：' | '?' | '？' | '!' | '！')
    })
}

/// 阶段胶囊关键词防“人名挤占”：
/// 优先保留非人名实体话题词，并将已知群友名/外号上限严格收在 2 个（即便整组全是人名也同样截断至 2 个）。
pub(super) fn cap_episode_person_keywords(
    sanitized: &str,
    known_human_names: &HashSet<String>,
) -> String {
    if sanitized.trim().is_empty() || known_human_names.is_empty() {
        return sanitized.to_string();
    }
    let mut topics: Vec<&str> = Vec::new();
    let mut persons: Vec<&str> = Vec::new();
    for tok in split_alias_tokens(sanitized) {
        let low = tok.to_ascii_lowercase();
        if known_human_names.contains(&low) {
            persons.push(tok);
        } else {
            topics.push(tok);
        }
    }
    persons.truncate(MAX_EPISODE_PERSON_KEYWORDS);
    topics.extend(persons);
    topics.truncate(MAX_EPISODE_KEYWORDS);
    topics.join(",")
}

/// 高峰刷屏期防碎片胶囊：仅当 `stride >= 20`、本批时间跨度不足 10 分钟、距末条仍不足 10 分钟（群仍在活跃），
/// 且尚未凑满两批合并上限时才暂缓折叠；一旦达到 10 分钟跨度、静默 10 分钟或凑满上限立刻放行。
fn should_defer_rapid_group_fold(
    stride: usize,
    rows_len: usize,
    batch_cap: usize,
    span_secs: i64,
    idle_secs: i64,
    pending_ids: i64,
) -> bool {
    stride >= 20
        && span_secs < EPISODE_FOLD_MIN_GROUP_SPAN_SECS
        && idle_secs < EPISODE_FOLD_MIN_GROUP_SPAN_SECS
        && rows_len < batch_cap
        && pending_ids <= batch_cap as i64
}

#[cfg(test)]
mod tests {
    use super::{
        cap_episode_person_keywords, sanitize_episode_keywords, should_defer_rapid_group_fold,
    };
    use std::collections::HashSet;

    #[test]
    fn sanitize_episode_keywords_strips_peer_ai_prefix_before_ban_check() {
        let out = sanitize_episode_keywords(
            "雨爱二创,同行AI同行甲,同行AIgrok,同行AI:grok ？,:grok,同行AI：同行甲,同行AI,Re:Zero,蓝原",
            "小星",
            &["星宝".to_string()],
            &["同行甲".to_string(), "grok".to_string()],
        );
        assert_eq!(out, "雨爱二创,Re:Zero,蓝原");
    }

    #[test]
    fn rapid_group_fold_defers_short_burst_and_releases_on_span_idle_or_cap() {
        assert!(should_defer_rapid_group_fold(91, 91, 180, 420, 5, 91));
        assert!(!should_defer_rapid_group_fold(91, 91, 180, 720, 5, 91));
        assert!(!should_defer_rapid_group_fold(91, 91, 180, 420, 620, 91));
        assert!(!should_defer_rapid_group_fold(91, 180, 180, 480, 5, 182));
        assert!(!should_defer_rapid_group_fold(10, 10, 72, 10, 0, 10));
    }

    #[test]
    fn cap_episode_person_keywords_prioritizes_topics_and_caps_names() {
        let humans: HashSet<String> = ["阿甲", "阿乙", "阿丙", "阿丁", "阿戊"]
            .into_iter()
            .map(str::to_string)
            .collect();
        assert_eq!(
            cap_episode_person_keywords("阿甲,阿乙,地暖,阿丙,阿丁,椰子水,冬游", &humans),
            "地暖,椰子水,冬游,阿甲,阿乙"
        );
        assert_eq!(
            cap_episode_person_keywords("阿甲,阿乙,阿丙,阿丁", &humans),
            "阿甲,阿乙",
            "全人名场景也应严格截断至最多 2 个人名且不清空"
        );
    }
}
