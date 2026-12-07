use super::{Store, StoreError};
use crate::util::{local_fixed_offset, lock_unpoisoned, truncate_chars};
use chrono::TimeZone;
use rusqlite::{params, OptionalExtension, TransactionBehavior};

const GROUP_HISTORY_FLOOR_ROWS: usize = 1200;
const PRIVATE_HISTORY_KEEP_ROWS: i64 = 240;
const BOT_SELF_KEEP_ROWS: i64 = 100;

pub type PrivateChunkWindow = (Vec<(String, String)>, bool, i64);

#[derive(Debug, Clone)]
pub struct PersistedGroupMessage {
    pub id: i64,
    pub message_id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub timestamp: i64,
    pub content: String,
    pub is_bot_self: bool,
}

#[derive(Debug, Clone)]
pub struct PersistedPrivateTurn {
    pub id: i64,
    pub role: String,
    pub content: String,
    pub created_ts: i64,
}

#[derive(Debug, Clone)]
pub struct BotSelfMessage {
    pub id: i64,
    pub group_id: String,
    pub message_id: String,
    pub timestamp: i64,
    pub content: String,
}

#[derive(Debug, Clone, Default)]
pub struct ContextWindowState {
    pub scope: String,
    pub window_start_id: i64,
    pub episode_cursor_id: i64,
    pub bot_self_cursor_id: i64,
    pub updated_ts: i64,
}

impl Store {
    pub fn recent_private_turns(
        &self,
        session_key: &str,
        max_messages: usize,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT role, content FROM (
                SELECT id, role, content FROM private_turns
                WHERE session_key = ?1
                ORDER BY id DESC
                LIMIT ?2
             ) ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_key, max_messages.max(1) as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 分块滚窗读取私聊短期历史（攒满 `max_messages` 再整块裁回 `min_messages`，保护多轮前缀 KV Cache）。
    /// 返回 `(history_pairs, window_trimmed, trimmed_upper_id)`。
    pub fn load_private_chunked_window(
        &self,
        session_key: &str,
        min_messages: usize,
        max_messages: usize,
        now_ts: i64,
    ) -> Result<PrivateChunkWindow, StoreError> {
        let min_m = min_messages.max(4);
        let max_m = max_messages.max(min_m + 2);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let start_id: i64 = tx
            .query_row(
                "SELECT window_start_id FROM group_context_state WHERE scope = ?1",
                params![session_key],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);

        let mut stmt = tx.prepare(
            "SELECT id, role, content FROM private_turns
             WHERE session_key = ?1 AND id >= ?2
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_key, start_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut items = Vec::new();
        for row in rows {
            items.push(row?);
        }
        drop(stmt);

        let mut trimmed = false;
        let mut trimmed_upper_id = 0i64;
        let mut cold_cursor_anchor = 0i64;
        if items.len() > max_m {
            let cut = items.len().saturating_sub(min_m);
            if cut > 0 {
                let chunk_span = max_m.saturating_sub(min_m).max(2);
                if start_id <= 0 && cut > chunk_span {
                    // 私聊冷升级已有大量历史时，只将最近 1 块纳入折叠，跳过更老旧账防积压失真
                    cold_cursor_anchor = items[cut - chunk_span - 1].0;
                }
                trimmed_upper_id = items[cut - 1].0;
                items.drain(0..cut);
                trimmed = true;
            }
        }
        // 确保窗口从 user 轮次起步以符合 OpenAI 对话角色交替，同时推进 trimmed_upper_id 防奇数配置漏折
        if items.first().is_some_and(|(_, role, _)| role == "assistant") && items.len() > 1 {
            let (dropped_id, _, _) = items.remove(0);
            if trimmed {
                trimmed_upper_id = trimmed_upper_id.max(dropped_id);
            }
        }
        let new_start = items.first().map(|(id, _, _)| *id).unwrap_or(start_id);
        if new_start != start_id && new_start > 0 {
            tx.execute(
                "INSERT INTO group_context_state (scope, window_start_id, episode_cursor_id, bot_self_cursor_id, updated_ts)
                 VALUES (?1, ?2, ?3, 0, ?4)
                 ON CONFLICT(scope) DO UPDATE SET
                   window_start_id = excluded.window_start_id,
                   episode_cursor_id = MAX(group_context_state.episode_cursor_id, excluded.episode_cursor_id),
                   updated_ts = excluded.updated_ts",
                params![session_key, new_start, cold_cursor_anchor, now_ts],
            )?;
        }
        tx.commit()?;
        let pairs = items.into_iter().map(|(_, r, c)| (r, c)).collect();
        Ok((pairs, trimmed, trimmed_upper_id))
    }

    pub fn append_private_exchange(
        &self,
        session_key: &str,
        user_text: &str,
        assistant_text: &str,
        now_ts: i64,
    ) -> Result<(), StoreError> {
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO private_turns (session_key, role, content, created_ts) VALUES (?1, 'user', ?2, ?3)",
            params![session_key, user_text, now_ts],
        )?;
        tx.execute(
            "INSERT INTO private_turns (session_key, role, content, created_ts) VALUES (?1, 'assistant', ?2, ?3)",
            params![session_key, assistant_text, now_ts],
        )?;
        // 保留最近 240 行私聊历史，充裕缓冲支撑无损水位线提炼与溢出胶囊折叠
        tx.execute(
            "DELETE FROM private_turns WHERE session_key = ?1 AND id NOT IN (
                SELECT id FROM private_turns WHERE session_key = ?1 ORDER BY id DESC LIMIT ?2
             )",
            params![session_key, PRIVATE_HISTORY_KEEP_ROWS],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_private_turns_after_id(
        &self,
        session_key: &str,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<PersistedPrivateTurn>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let capped = limit.clamp(1, 200) as i64;
        let mut out = Vec::new();
        if after_id <= 0 {
            let mut stmt = conn.prepare(
                "SELECT id, role, content, created_ts FROM (
                    SELECT id, role, content, created_ts FROM private_turns
                    WHERE session_key = ?1
                    ORDER BY id DESC
                    LIMIT ?2
                 ) ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![session_key, capped], map_private_turn)?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, role, content, created_ts
                 FROM private_turns
                 WHERE session_key = ?1 AND id > ?2
                 ORDER BY id ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![session_key, after_id, capped], map_private_turn)?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_group_recent_message(
        &self,
        group_id: &str,
        message_id: &str,
        sender_id: &str,
        sender_name: &str,
        timestamp: i64,
        content: &str,
        is_bot_self: bool,
        keep_limit: usize,
    ) -> Result<i64, StoreError> {
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO group_recent_messages
             (group_id, message_id, sender_id, sender_name, timestamp, content, is_bot_self)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                group_id,
                message_id,
                sender_id,
                sender_name,
                timestamp,
                content,
                i64::from(is_bot_self)
            ],
        )?;
        let row_id = tx.last_insert_rowid();
        if is_bot_self {
            let compact = truncate_chars(content.trim(), 220);
            if !compact.is_empty() {
                tx.execute(
                    "INSERT INTO bot_self_messages (group_id, message_id, timestamp, content, recent_msg_id)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![group_id, message_id, timestamp, compact, row_id],
                )?;
                tx.execute(
                    "DELETE FROM bot_self_messages WHERE group_id = ?1 AND id NOT IN (
                        SELECT id FROM bot_self_messages WHERE group_id = ?1 ORDER BY id DESC LIMIT ?2
                     )",
                    params![group_id, BOT_SELF_KEEP_ROWS],
                )?;
            }
        }
        let limit = keep_limit.max(GROUP_HISTORY_FLOOR_ROWS) as i64;
        tx.execute(
            "DELETE FROM group_recent_messages WHERE group_id = ?1 AND id NOT IN (
                SELECT id FROM group_recent_messages WHERE group_id = ?1 ORDER BY id DESC LIMIT ?2
             )",
            params![group_id, limit],
        )?;
        tx.commit()?;
        Ok(row_id)
    }

    pub fn load_group_recent_messages(
        &self,
        group_id: &str,
        limit: usize,
    ) -> Result<Vec<PersistedGroupMessage>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT id, message_id, sender_id, sender_name, timestamp, content, is_bot_self FROM (
                SELECT id, message_id, sender_id, sender_name, timestamp, content, is_bot_self
                FROM group_recent_messages
                WHERE group_id = ?1
                ORDER BY id DESC
                LIMIT ?2
             ) ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![group_id, limit.max(1) as i64], map_group_msg)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 重启恢复专用：优先从持久化的 `window_start_id` 起原位恢复热窗；
    /// 若实际积压行数已超过 `max_cap`（例如调小窗口上限或崩溃未推起点），保留尾部最新 `fallback_min` 条绝不截丢最新消息！
    pub fn load_group_messages_from_window_start(
        &self,
        group_id: &str,
        fallback_min: usize,
        max_cap: usize,
        now_ts: i64,
    ) -> Result<(Vec<PersistedGroupMessage>, i64), StoreError> {
        let scope = format!("group_{group_id}");
        let state = self.get_context_state(&scope)?;
        let cap = max_cap.max(1);
        let min_keep = fallback_min.max(1).min(cap);
        if state.window_start_id > 0 {
            let out = {
                let conn = lock_unpoisoned(&self.conn);
                let mut stmt = conn.prepare(
                    "SELECT id, message_id, sender_id, sender_name, timestamp, content, is_bot_self
                     FROM group_recent_messages
                     WHERE group_id = ?1 AND id >= ?2
                     ORDER BY id ASC",
                )?;
                let rows = stmt.query_map(params![group_id, state.window_start_id], map_group_msg)?;
                let mut vec = Vec::new();
                for row in rows {
                    vec.push(row?);
                }
                vec
            };
            if !out.is_empty() {
                if out.len() > cap {
                    let cut = out.len().saturating_sub(min_keep);
                    let tail = out.into_iter().skip(cut).collect::<Vec<_>>();
                    let new_start = tail.first().map(|m| m.id).unwrap_or(state.window_start_id);
                    let _ = self.update_window_start_id(&scope, new_start, now_ts);
                    return Ok((tail, new_start));
                }
                let actual_start = out.first().map(|m| m.id).unwrap_or(state.window_start_id);
                return Ok((out, actual_start));
            }
        }
        let fallback = self.load_group_recent_messages(group_id, min_keep)?;
        let start = fallback.first().map(|m| m.id).unwrap_or(0);
        if start > 0 {
            let _ = self.init_context_window_if_unset(&scope, start, now_ts);
        }
        Ok((fallback, start))
    }

    pub fn list_group_messages_after_id(
        &self,
        group_id: &str,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<PersistedGroupMessage>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let capped = limit.clamp(1, 200) as i64;
        let mut out = Vec::new();
        if after_id <= 0 {
            let mut stmt = conn.prepare(
                "SELECT id, message_id, sender_id, sender_name, timestamp, content, is_bot_self FROM (
                    SELECT id, message_id, sender_id, sender_name, timestamp, content, is_bot_self
                    FROM group_recent_messages
                    WHERE group_id = ?1
                    ORDER BY id DESC
                    LIMIT ?2
                 ) ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![group_id, capped], map_group_msg)?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, message_id, sender_id, sender_name, timestamp, content, is_bot_self
                 FROM group_recent_messages
                 WHERE group_id = ?1 AND id > ?2
                 ORDER BY id ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![group_id, after_id, capped], map_group_msg)?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    /// 读取区间 `(after_id, up_to_id]` 的群聊消息（供溢出自动折叠精准消费被裁出热窗的旧段，一条不漏）。
    pub fn list_group_messages_in_range(
        &self,
        group_id: &str,
        after_id: i64,
        up_to_id: i64,
        limit: usize,
    ) -> Result<Vec<PersistedGroupMessage>, StoreError> {
        if up_to_id <= after_id {
            return Ok(Vec::new());
        }
        let conn = lock_unpoisoned(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT id, message_id, sender_id, sender_name, timestamp, content, is_bot_self
             FROM group_recent_messages
             WHERE group_id = ?1 AND id > ?2 AND id <= ?3
             ORDER BY id ASC
             LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            params![group_id, after_id, up_to_id, limit.clamp(1, 200) as i64],
            map_group_msg,
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 读取 Bot 在本群的独立自身发言记录（严格 `id ASC`）：
    /// - `before_boundary = Some((recent_msg_id, ts_fallback))` 时仅返回严格早于热窗首行主键的发言
    ///   （对旧表 `recent_msg_id == 0` 行平滑回退至 `timestamp < ts_fallback`），彻底规避时钟偏差与同秒多段丢失；
    /// - `before_boundary = None` 时返回最近 `limit` 条自身发言（供 Jev 读空气/晒图门禁防复读）。
    pub fn list_bot_self_messages_asc(
        &self,
        group_id: &str,
        before_boundary: Option<(i64, i64)>,
        limit: usize,
    ) -> Result<Vec<BotSelfMessage>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let cap = limit.clamp(1, 80) as i64;
        let mut out = Vec::new();
        if let Some((msg_id_cut, ts_cut)) = before_boundary {
            let mut stmt = conn.prepare(
                "SELECT id, group_id, message_id, timestamp, content FROM (
                    SELECT id, group_id, message_id, timestamp, content
                    FROM bot_self_messages
                    WHERE group_id = ?1
                      AND ((recent_msg_id > 0 AND ?2 > 0 AND recent_msg_id < ?2)
                           OR ((recent_msg_id <= 0 OR ?2 <= 0) AND timestamp < ?3))
                    ORDER BY id DESC
                    LIMIT ?4
                 ) ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![group_id, msg_id_cut, ts_cut, cap], map_bot_self)?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, group_id, message_id, timestamp, content FROM (
                    SELECT id, group_id, message_id, timestamp, content
                    FROM bot_self_messages
                    WHERE group_id = ?1
                    ORDER BY id DESC
                    LIMIT ?2
                 ) ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![group_id, cap], map_bot_self)?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    pub fn format_bot_self_block(
        &self,
        msgs: &[BotSelfMessage],
        header: &str,
        max_chars_per_item: usize,
    ) -> Option<String> {
        if msgs.is_empty() {
            return None;
        }
        let offset = local_fixed_offset(self.tz_offset_hours);
        let mut lines = Vec::with_capacity(msgs.len() + 1);
        lines.push(header.to_string());
        for m in msgs {
            let ts_label = match offset.timestamp_opt(m.timestamp, 0).single() {
                Some(dt) => dt.format("%m-%d %H:%M").to_string(),
                None => "--/-- --:--".to_string(),
            };
            let clean = m.content.replace('\n', " ");
            lines.push(format!(
                "- [{ts_label}] {}",
                truncate_chars(&clean, max_chars_per_item)
            ));
        }
        Some(lines.join("\n"))
    }

    pub fn list_private_turns_in_range(
        &self,
        session_key: &str,
        after_id: i64,
        up_to_id: i64,
        limit: usize,
    ) -> Result<Vec<PersistedPrivateTurn>, StoreError> {
        if up_to_id <= after_id {
            return Ok(Vec::new());
        }
        let conn = lock_unpoisoned(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT id, role, content, created_ts
             FROM private_turns
             WHERE session_key = ?1 AND id > ?2 AND id <= ?3
             ORDER BY id ASC
             LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            params![session_key, after_id, up_to_id, limit.clamp(1, 200) as i64],
            map_private_turn,
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn update_group_recent_message_content(
        &self,
        group_id: &str,
        message_id: &str,
        new_content: &str,
    ) -> Result<(), StoreError> {
        if message_id.is_empty() {
            return Ok(());
        }
        let conn = lock_unpoisoned(&self.conn);
        conn.execute(
            "UPDATE group_recent_messages SET content = ?3 WHERE group_id = ?1 AND message_id = ?2",
            params![group_id, message_id, new_content],
        )?;
        Ok(())
    }

    pub fn list_persisted_group_ids(&self) -> Result<Vec<String>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let mut stmt = conn.prepare("SELECT DISTINCT group_id FROM group_recent_messages")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

fn map_private_turn(r: &rusqlite::Row<'_>) -> Result<PersistedPrivateTurn, rusqlite::Error> {
    Ok(PersistedPrivateTurn {
        id: r.get(0)?,
        role: r.get(1)?,
        content: r.get(2)?,
        created_ts: r.get(3)?,
    })
}

fn map_group_msg(r: &rusqlite::Row<'_>) -> Result<PersistedGroupMessage, rusqlite::Error> {
    Ok(PersistedGroupMessage {
        id: r.get(0)?,
        message_id: r.get(1)?,
        sender_id: r.get(2)?,
        sender_name: r.get(3)?,
        timestamp: r.get(4)?,
        content: r.get(5)?,
        is_bot_self: r.get::<_, i64>(6)? != 0,
    })
}

fn map_bot_self(r: &rusqlite::Row<'_>) -> Result<BotSelfMessage, rusqlite::Error> {
    Ok(BotSelfMessage {
        id: r.get(0)?,
        group_id: r.get(1)?,
        message_id: r.get(2)?,
        timestamp: r.get(3)?,
        content: r.get(4)?,
    })
}
