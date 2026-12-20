use super::{BufferedGroupEntry, GroupContextBuffer};
use crate::models::MediaAttachment;
use crate::util::{local_fixed_offset, lock_unpoisoned};
use chrono::TimeZone;
use std::collections::HashSet;

impl GroupContextBuffer {
    /// 根据群内近期发言记录将 QQ 号还原为群昵称（同时兼容 `QQ:100002` 与纯数字 `100002`）
    pub fn resolve_qq_name(&self, group_id: &str, raw_target: &str) -> String {
        let qq = match raw_target.strip_prefix("QQ:") {
            Some(stripped) if !stripped.is_empty() => stripped,
            None if !raw_target.is_empty() && raw_target.chars().all(|c| c.is_ascii_digit()) => {
                raw_target
            }
            _ => return raw_target.to_string(),
        };
        let guard = lock_unpoisoned(&self.inner);
        if let Some(queue) = guard.get(group_id) {
            if let Some(found) = queue.iter().rev().find(|e| e.sender_id == qq) {
                if !found.sender_name.is_empty() {
                    return found.sender_name.clone();
                }
            }
        }
        raw_target.to_string()
    }

    pub fn find_message_summary(&self, group_id: &str, message_id: &str) -> Option<String> {
        if message_id.is_empty() {
            return None;
        }
        let guard = lock_unpoisoned(&self.inner);
        let queue = guard.get(group_id)?;
        queue
            .iter()
            .rev()
            .find(|e| e.message_id == message_id)
            .map(|e| {
                if e.is_bot_self {
                    format!("{}(我): {}", self.bot_name, e.content)
                } else {
                    format!("{}(QQ:{}): {}", e.sender_name, e.sender_id, e.content)
                }
            })
    }

    pub fn find_message_images(&self, group_id: &str, message_id: &str) -> Vec<MediaAttachment> {
        if message_id.is_empty() {
            return Vec::new();
        }
        let guard = lock_unpoisoned(&self.inner);
        let Some(queue) = guard.get(group_id) else {
            return Vec::new();
        };
        queue
            .iter()
            .rev()
            .find(|e| e.message_id == message_id)
            .map(|e| e.images.clone())
            .unwrap_or_default()
    }

    /// 查找本群最近 `within_secs` 秒内刚发过的最新一条【正经图片/截图】附件（跳过普通表情包，严格排除未来时间戳）。
    pub fn recent_group_images(
        &self,
        group_id: &str,
        ref_ts: i64,
        within_secs: i64,
        only_unconsumed: bool,
    ) -> (Option<String>, Vec<MediaAttachment>) {
        let guard = lock_unpoisoned(&self.inner);
        let Some(queue) = guard.get(group_id) else {
            return (None, Vec::new());
        };
        queue
            .iter()
            .rev()
            .find(|e| {
                (!only_unconsumed || !e.images_consumed)
                    && e.images.iter().any(|img| !img.is_sticker)
                    && is_within_past_window(e.timestamp, ref_ts, within_secs)
            })
            .map(|e| {
                let imgs = e
                    .images
                    .iter()
                    .filter(|img| !img.is_sticker)
                    .cloned()
                    .collect();
                (
                    if e.message_id.is_empty() {
                        None
                    } else {
                        Some(e.message_id.clone())
                    },
                    imgs,
                )
            })
            .unwrap_or((None, Vec::new()))
    }

    /// 查找本群最近 `within_secs` 秒内最多 `max_entries` 条含【正经图片/截图】的历史消息（按时间正序旧->新返回），
    /// 避免短时间内连发两张图后，群友追问前一张图时只补捞到最新一张导致指鹿为马。
    pub fn recent_group_image_entries(
        &self,
        group_id: &str,
        ref_ts: i64,
        within_secs: i64,
        max_entries: usize,
    ) -> Vec<(String, String, i64, Vec<MediaAttachment>)> {
        if max_entries == 0 {
            return Vec::new();
        }
        let guard = lock_unpoisoned(&self.inner);
        let Some(queue) = guard.get(group_id) else {
            return Vec::new();
        };
        let mut found = Vec::with_capacity(max_entries);
        for e in queue.iter().rev() {
            if !is_within_past_window(e.timestamp, ref_ts, within_secs) {
                continue;
            }
            let imgs: Vec<MediaAttachment> =
                e.images.iter().filter(|img| !img.is_sticker).cloned().collect();
            if imgs.is_empty() {
                continue;
            }
            found.push((e.message_id.clone(), e.sender_name.clone(), e.timestamp, imgs));
            if found.len() >= max_entries {
                break;
            }
        }
        found.reverse();
        found
    }

    /// 查找同一发言人最近 `within_secs` 秒内刚发的【正经图片/截图】
    /// （`only_unconsumed=true` 保证同一张图不会在 90 秒内被后续无关文本反复误附带）。
    pub fn recent_sender_images(
        &self,
        group_id: &str,
        sender_id: &str,
        ref_ts: i64,
        within_secs: i64,
        only_unconsumed: bool,
    ) -> (Option<String>, Vec<MediaAttachment>) {
        if sender_id.is_empty() {
            return (None, Vec::new());
        }
        let guard = lock_unpoisoned(&self.inner);
        let Some(queue) = guard.get(group_id) else {
            return (None, Vec::new());
        };
        queue
            .iter()
            .rev()
            .find(|e| {
                e.sender_id == sender_id
                    && (!only_unconsumed || !e.images_consumed)
                    && e.images.iter().any(|img| !img.is_sticker)
                    && is_within_past_window(e.timestamp, ref_ts, within_secs)
            })
            .map(|e| {
                let imgs = e
                    .images
                    .iter()
                    .filter(|img| !img.is_sticker)
                    .cloned()
                    .collect();
                (
                    if e.message_id.is_empty() {
                        None
                    } else {
                        Some(e.message_id.clone())
                    },
                    imgs,
                )
            })
            .unwrap_or((None, Vec::new()))
    }

    pub fn count_messages_since(
        &self,
        group_id: &str,
        since_ts: i64,
        exclude_msg_ids: &[String],
    ) -> usize {
        let guard = lock_unpoisoned(&self.inner);
        let Some(queue) = guard.get(group_id) else {
            return 0;
        };
        queue
            .iter()
            .filter(|e| {
                !e.is_bot_self
                    && e.timestamp > since_ts
                    && (e.message_id.is_empty()
                        || !exclude_msg_ids.iter().any(|id| id == &e.message_id))
            })
            .count()
    }

    /// 检测在锚点消息（`anchor_msg_ids`）之后是否已有同行 Bot 在本群发过言（严格按入站队列序判定，兼容同秒到达）。
    pub fn has_peer_bot_reply_since(
        &self,
        group_id: &str,
        since_ts: i64,
        peer_bot_qq: &HashSet<String>,
        anchor_msg_ids: &[String],
    ) -> bool {
        if peer_bot_qq.is_empty() {
            return false;
        }
        let guard = lock_unpoisoned(&self.inner);
        let Some(queue) = guard.get(group_id) else {
            return false;
        };
        if let Some(anchor_pos) = queue.iter().rposition(|e| {
            !e.message_id.is_empty() && anchor_msg_ids.iter().any(|id| id == &e.message_id)
        }) {
            return queue
                .iter()
                .skip(anchor_pos + 1)
                .any(|e| !e.is_bot_self && peer_bot_qq.contains(&e.sender_id));
        }
        queue
            .iter()
            .any(|e| !e.is_bot_self && e.timestamp > since_ts && peer_bot_qq.contains(&e.sender_id))
    }

    /// 拎出【目标发言人】在 `ref_ts` 之前 `within_secs` 秒内的最多 `max_items` 条原话（严禁抓取未来时间戳）。
    pub fn recent_sender_lines(
        &self,
        group_id: &str,
        sender_id: &str,
        ref_ts: i64,
        within_secs: i64,
        max_items: usize,
        exclude_msg_ids: &[String],
    ) -> Option<String> {
        if sender_id.is_empty() || max_items == 0 {
            return None;
        }
        let guard = lock_unpoisoned(&self.inner);
        let queue = guard.get(group_id)?;
        let matched: Vec<BufferedGroupEntry> = queue
            .iter()
            .filter(|e| {
                !e.is_bot_self
                    && e.sender_id == sender_id
                    && (within_secs <= 0 || is_within_past_window(e.timestamp, ref_ts, within_secs))
                    && (e.message_id.is_empty()
                        || !exclude_msg_ids.iter().any(|id| id == &e.message_id))
            })
            .cloned()
            .collect();
        drop(guard);

        if matched.is_empty() {
            return None;
        }
        let skip = matched.len().saturating_sub(max_items);
        let offset = local_fixed_offset(self.tz_offset_hours);
        let lines: Vec<String> = matched[skip..]
            .iter()
            .map(|e| {
                let time_str = offset
                    .timestamp_opt(e.timestamp, 0)
                    .single()
                    .map(|dt| dt.format("%H:%M:%S").to_string())
                    .unwrap_or_else(|| "--:--:--".to_string());
                let clean = e.content.replace("[图片]", "[未查看的历史图片]");
                format!("[{time_str}] {clean}")
            })
            .collect();
        Some(lines.join("\n"))
    }

    pub fn recent_human_contents_excluding(
        &self,
        group_id: &str,
        max_items: usize,
        exclude_msg_ids: &[String],
        bot_qq: &str,
        peer_bot_qq: &HashSet<String>,
        blocked_bot_qq: &HashSet<String>,
    ) -> String {
        let guard = lock_unpoisoned(&self.inner);
        let Some(queue) = guard.get(group_id) else {
            return String::new();
        };
        let filtered: Vec<String> = queue
            .iter()
            .filter(|e| {
                !e.is_bot_self
                    && e.sender_id != bot_qq
                    && !peer_bot_qq.contains(&e.sender_id)
                    && !blocked_bot_qq.contains(&e.sender_id)
                    && (e.message_id.is_empty()
                        || !exclude_msg_ids.iter().any(|id| id == &e.message_id))
            })
            .map(|e| strip_thread_prefix_markers(&e.content).to_string())
            .filter(|s| !s.is_empty())
            .collect();
        drop(guard);

        let skip = filtered.len().saturating_sub(max_items);
        filtered[skip..].join("\n")
    }

    pub fn format_for_prompt(&self, group_id: &str, max_items: usize) -> String {
        self.format_for_prompt_excluding(group_id, max_items, &[])
    }

    /// 格式化热窗上下文：折叠同一群友连续纯 `[表情包]` 刷屏，保持其余历史行 100% Append-only 前缀稳定！
    pub fn format_for_prompt_excluding(
        &self,
        group_id: &str,
        max_items: usize,
        exclude_msg_ids: &[String],
    ) -> String {
        let guard = lock_unpoisoned(&self.inner);
        let Some(queue) = guard.get(group_id) else {
            return "（暂无近期群聊上下文）".to_string();
        };
        let filtered: Vec<BufferedGroupEntry> = queue
            .iter()
            .filter(|e| {
                e.message_id.is_empty() || !exclude_msg_ids.iter().any(|id| id == &e.message_id)
            })
            .cloned()
            .collect();
        drop(guard);

        if filtered.is_empty() {
            return "（暂无近期群聊上下文）".to_string();
        }
        let skip = filtered.len().saturating_sub(max_items);
        let items = &filtered[skip..];
        let offset = local_fixed_offset(self.tz_offset_hours);

        let mut lines: Vec<String> = Vec::with_capacity(items.len());
        let mut i = 0usize;
        while i < items.len() {
            let item = &items[i];
            let time_str = offset
                .timestamp_opt(item.timestamp, 0)
                .single()
                .map(|dt| dt.format("%H:%M:%S").to_string())
                .unwrap_or_else(|| "--:--:--".to_string());
            if item.is_bot_self {
                lines.push(format!("[{time_str}] {}(我): {}", self.bot_name, item.content));
                i += 1;
                continue;
            }
            if is_pure_sticker_content(&item.content) {
                // 保持首条 `[表情包]` 原文字节不变（绝不原地改写为 `[表情包 ×N]` 击穿已缓存 KV 前缀），
                // 仅静默折叠紧随其后的同一发言人连续纯表情包刷屏。
                lines.push(format!(
                    "[{time_str}] {}(QQ:{}): {}",
                    item.sender_name, item.sender_id, item.content
                ));
                let mut count = 1usize;
                while i + count < items.len() {
                    let next = &items[i + count];
                    if !next.is_bot_self
                        && next.sender_id == item.sender_id
                        && is_pure_sticker_content(&next.content)
                    {
                        count += 1;
                    } else {
                        break;
                    }
                }
                i += count;
                continue;
            }
            let display_content = item.content.replace("[图片]", "[未查看的历史图片]");
            lines.push(format!(
                "[{time_str}] {}(QQ:{}): {}",
                item.sender_name, item.sender_id, display_content
            ));
            i += 1;
        }
        lines.join("\n")
    }

    /// 检查近期 `within_secs` 秒内自身是否已在同群发送过完全相同或高度雷同的长回复（防重复点名/瞬时并发触发双发）。
    pub fn has_recent_duplicate_self_reply(
        &self,
        group_id: &str,
        candidate: &str,
        now_ts: i64,
        within_secs: i64,
    ) -> bool {
        let cand = normalize_reply_for_dedup(candidate);
        if cand.len() < 16 {
            return false;
        }
        let guard = lock_unpoisoned(&self.inner);
        let Some(queue) = guard.get(group_id) else {
            return false;
        };
        for entry in queue.iter().rev() {
            if !entry.is_bot_self {
                continue;
            }
            if !is_within_past_window(entry.timestamp, now_ts, within_secs) {
                continue;
            }
            let prev = normalize_reply_for_dedup(&entry.content);
            if prev.len() < 16 {
                continue;
            }
            if prev == cand || char_bigram_jaccard(&cand, &prev) >= 0.85 {
                return true;
            }
        }
        false
    }
}

fn normalize_reply_for_dedup(raw: &str) -> Vec<char> {
    let stripped = raw
        .trim()
        .strip_prefix("[语音]")
        .unwrap_or(raw)
        .trim();
    stripped
        .chars()
        .flat_map(|c| c.to_lowercase())
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn char_bigram_jaccard(a: &[char], b: &[char]) -> f64 {
    if a.len() < 2 || b.len() < 2 {
        return 0.0;
    }
    let set_a: std::collections::HashSet<(char, char)> = a.windows(2).map(|w| (w[0], w[1])).collect();
    let set_b: std::collections::HashSet<(char, char)> = b.windows(2).map(|w| (w[0], w[1])).collect();
    let union = set_a.union(&set_b).count();
    if union == 0 {
        return 0.0;
    }
    set_a.intersection(&set_b).count() as f64 / union as f64
}

fn is_within_past_window(entry_ts: i64, ref_ts: i64, within_secs: i64) -> bool {
    if entry_ts <= 0 {
        return ref_ts <= 0;
    }
    entry_ts <= ref_ts && (ref_ts - entry_ts) <= within_secs
}

fn is_pure_sticker_content(content: &str) -> bool {
    let body = strip_thread_prefix_markers(content).trim();
    matches!(body, "[表情包]" | "[动画表情]" | "[表情]")
}

fn strip_thread_prefix_markers(mut raw: &str) -> &str {
    loop {
        let trimmed = raw.trim_start();
        if let Some(after_open) = trimmed
            .strip_prefix("[回复 ")
            .or_else(|| trimmed.strip_prefix("[对 "))
        {
            if let Some(close) = after_open.find(']') {
                raw = &after_open[close + 1..];
                continue;
            }
        }
        return trimmed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::MediaKind;

    fn sample_entry(id: i64, msg_id: &str, sender: &str, ts: i64, content: &str) -> BufferedGroupEntry {
        BufferedGroupEntry {
            db_id: id,
            message_id: msg_id.to_string(),
            sender_id: sender.to_string(),
            sender_name: format!("U{sender}"),
            timestamp: ts,
            content: content.to_string(),
            images: Vec::new(),
            images_consumed: false,
            is_bot_self: false,
        }
    }

    #[test]
    fn chunked_window_only_trims_when_exceeding_max_and_collapses_stickers() {
        let buf = GroupContextBuffer::new(3, 5, 8, "小星");
        for i in 1..=5 {
            assert!(buf.push("g1", sample_entry(i, &format!("m{i}"), "100", 1000 + i, "hi")).is_none());
        }
        let trim = buf
            .push("g1", sample_entry(6, "m6", "100", 1006, "hi"))
            .expect("should trim on 6th message");
        assert_eq!(trim.trimmed_count, 3);
        assert_eq!(trim.trimmed_upper_id, 3);
        assert_eq!(trim.new_window_start_id, 4);
        assert_eq!(trim.oldest_kept_ts, 1004);

        let sbuf = GroupContextBuffer::new(10, 20, 8, "小星");
        sbuf.push("g2", sample_entry(1, "s1", "100", 1000, "[表情包]"));
        sbuf.push("g2", sample_entry(2, "s2", "100", 1001, "[表情包]"));
        sbuf.push("g2", sample_entry(3, "s3", "100", 1002, "[表情包]"));
        sbuf.push("g2", sample_entry(4, "s4", "200", 1003, "哈哈"));
        let formatted = sbuf.format_for_prompt("g2", 20);
        assert!(formatted.contains(": [表情包]\n"));
        assert!(!formatted.contains("[表情包 ×"));
        assert_eq!(formatted.matches("[表情包]").count(), 1);
        assert!(formatted.contains("哈哈"));
    }

    #[test]
    fn recent_images_respect_consumed_flag_and_reject_future_ts() {
        let buf = GroupContextBuffer::new(10, 20, 8, "小星");
        let mut e = sample_entry(1, "img1", "100", 2000, "[图片]");
        e.images.push(MediaAttachment {
            kind: MediaKind::Image,
            url: Some("https://example.com/a.jpg".to_string()),
            file: None,
            is_sticker: false,
        });
        buf.push("g1", e);

        // 拒绝未来时间戳（ref_ts=1990 < entry_ts=2000）
        let (_, future_imgs) = buf.recent_sender_images("g1", "100", 1990, 90, true);
        assert!(future_imgs.is_empty());

        // 正常过去窗内首次召回成功
        let (mid, imgs) = buf.recent_sender_images("g1", "100", 2010, 25, true);
        assert_eq!(mid.as_deref(), Some("img1"));
        assert_eq!(imgs.len(), 1);

        // 消费后，普通文字不再重复附带；但显式视觉追问（only_unconsumed=false）仍可召回
        buf.mark_images_consumed("g1", &["img1".to_string()]);
        let (_, again) = buf.recent_sender_images("g1", "100", 2020, 90, true);
        assert!(again.is_empty());
        let (_, explicit_ref) = buf.recent_sender_images("g1", "100", 2020, 90, false);
        assert_eq!(explicit_ref.len(), 1);
    }

    #[test]
    fn has_peer_bot_reply_since_respects_arrival_order_even_in_same_second() {
        let buf = GroupContextBuffer::new(10, 20, 8, "小星");
        let peers = HashSet::from(["77777".to_string()]);
        buf.push("g1", sample_entry(1, "p_before", "77777", 1000, "旧发言"));
        buf.push("g1", sample_entry(2, "h_q", "100", 1000, "这支战队是什么背景"));
        buf.push("g1", sample_entry(3, "h_other", "200", 1001, "围观一下"));
        assert!(!buf.has_peer_bot_reply_since("g1", 1000, &peers, &["h_q".to_string()]));

        buf.push("g1", sample_entry(4, "p_after", "77777", 1003, "老牌强队介绍"));
        assert!(buf.has_peer_bot_reply_since("g1", 1000, &peers, &["h_q".to_string()]));
    }

    #[test]
    fn recent_duplicate_self_reply_detects_exact_and_near_verbatim_only() {
        let buf = GroupContextBuffer::new(10, 20, 8, "小星");
        let mut bot_reply = sample_entry(
            1,
            "b1",
            "10001",
            2000,
            "这个方案整体看下来其实挺稳的，只要把超时重试和幂等锁补齐就行，后面压测跑一下看看延迟",
        );
        bot_reply.is_bot_self = true;
        buf.push("g1", bot_reply);

        assert!(buf.has_recent_duplicate_self_reply(
            "g1",
            "这个方案整体看下来其实挺稳的，只要把超时重试和幂等锁补齐就行，后面压测跑一下看看延迟！",
            2029,
            120
        ));
        assert!(buf.has_recent_duplicate_self_reply(
            "g1",
            "这个方案整体看下来其实挺稳的，只要把超时重试和幂等锁补齐就行，后面压测跑一下看延迟",
            2060,
            120
        ));
        assert!(!buf.has_recent_duplicate_self_reply(
            "g1",
            "这个方案整体看下来其实挺稳的，只要把超时重试和幂等锁补齐就行，后面压测跑一下看看延迟",
            2130,
            120
        ));
        assert!(!buf.has_recent_duplicate_self_reply(
            "g1",
            "刚才测完日志看了下缓存命中率已经回到百分之六十七左右了，整体非常丝滑",
            2030,
            120
        ));
        let mut short_reply = sample_entry(2, "b2", "10001", 2035, "笑死这游戏更新真离谱");
        short_reply.is_bot_self = true;
        buf.push("g1", short_reply);
        assert!(!buf.has_recent_duplicate_self_reply("g1", "笑死这游戏更新真离谱", 2040, 120));
    }
}
