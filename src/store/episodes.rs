use super::history::ContextWindowState;
use super::memory_match::{
    build_bot_aliases_lower, is_bot_alias_token, keyword_matches_query, split_tokens,
    strip_query_metadata,
};
use super::{Store, StoreError};
use crate::util::{local_fixed_offset, lock_unpoisoned, truncate_chars};
use chrono::TimeZone;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use std::collections::HashSet;

#[derive(Debug, Clone)]
pub struct MemoryEpisodeRecord {
    pub id: i64,
    pub scope: String,
    pub start_ts: i64,
    pub end_ts: i64,
    pub source_end_msg_id: i64,
    pub summary: String,
    pub keywords: String,
    pub created_ts: i64,
}

impl Store {
    /// 原子落盘一条溢出折叠生成的“情景胶囊”并推进 `group_context_state.episode_cursor_id`。
    /// 只有折叠成功才推进游标，确保失败时不丢消息且绝不重复折叠。
    #[allow(clippy::too_many_arguments)]
    pub fn append_memory_episode(
        &self,
        scope: &str,
        start_ts: i64,
        end_ts: i64,
        source_end_msg_id: i64,
        summary: &str,
        keywords: &str,
        now_ts: i64,
    ) -> Result<bool, StoreError> {
        let clean_summary = truncate_chars(summary.trim(), 240);
        let clean_kw = truncate_chars(keywords.trim(), 160);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = if !clean_summary.is_empty() {
            tx.execute(
                "INSERT INTO memory_episodes
                 (scope, start_ts, end_ts, source_end_msg_id, summary, keywords, created_ts)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    scope,
                    start_ts,
                    end_ts,
                    source_end_msg_id,
                    clean_summary,
                    clean_kw,
                    now_ts
                ],
            )?;
            true
        } else {
            false
        };

        tx.execute(
            "INSERT INTO group_context_state (scope, window_start_id, episode_cursor_id, bot_self_cursor_id, updated_ts)
             VALUES (?1, 0, ?2, 0, ?3)
             ON CONFLICT(scope) DO UPDATE SET
               episode_cursor_id = MAX(group_context_state.episode_cursor_id, excluded.episode_cursor_id),
               updated_ts = excluded.updated_ts",
            params![scope, source_end_msg_id, now_ts],
        )?;
        tx.commit()?;
        Ok(inserted)
    }

    /// 读取常驻情景胶囊（严格按 `id ASC` 尾追加顺序）：
    /// 保留最近 `active_window_secs`（如 72 小时）内的全部胶囊，且保底至少保留最近 `min_keep_count`（如 30 条）防冷群失忆，
    /// 最多 `max_active` 条（默认 40）控制前缀体积。
    pub fn list_active_episodes_asc(
        &self,
        scope: &str,
        now_ts: i64,
        active_window_secs: i64,
        min_keep_count: usize,
        max_active: usize,
    ) -> Result<Vec<MemoryEpisodeRecord>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let cutoff = now_ts.saturating_sub(active_window_secs.max(3600));
        let limit_all = max_active.max(min_keep_count).clamp(1, 60) as i64;
        let mut stmt = conn.prepare(
            "SELECT id, scope, start_ts, end_ts, source_end_msg_id, summary, keywords, created_ts
             FROM memory_episodes
             WHERE scope = ?1
             ORDER BY id DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![scope, limit_all], map_episode_row)?;
        let mut recent_desc = Vec::new();
        for row in rows {
            recent_desc.push(row?);
        }
        if recent_desc.is_empty() {
            return Ok(Vec::new());
        }

        let mut picked = Vec::new();
        for (idx, ep) in recent_desc.into_iter().enumerate() {
            if idx < min_keep_count || ep.end_ts >= cutoff {
                picked.push(ep);
            } else {
                break;
            }
        }
        picked.reverse(); // 严格按 id ASC 尾追加，保护 Prefix KV Cache
        Ok(picked)
    }

    /// 对超过常驻窗口的归档历史情景胶囊按关键词动态召回（自动跳过机器人别名防误触发风暴）。
    pub fn recall_archived_episodes(
        &self,
        scope: &str,
        query_text: &str,
        before_id: i64,
        limit: usize,
        bot_aliases: &[String],
    ) -> Result<Vec<MemoryEpisodeRecord>, StoreError> {
        if before_id <= 1 || limit == 0 {
            return Ok(Vec::new());
        }
        let query_lower = strip_query_metadata(query_text).to_lowercase();
        if query_lower.trim().is_empty() {
            return Ok(Vec::new());
        }
        let bot_aliases_lower = build_bot_aliases_lower(bot_aliases);
        let conn = lock_unpoisoned(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT id, scope, start_ts, end_ts, source_end_msg_id, summary, keywords, created_ts
             FROM memory_episodes
             WHERE scope = ?1 AND id < ?2
             ORDER BY id DESC
             LIMIT 400",
        )?;
        let rows = stmt.query_map(params![scope, before_id], map_episode_row)?;
        let query_tokens: Vec<String> = split_tokens(&query_lower)
            .into_iter()
            .filter(|t| t.chars().count() >= 2 && !is_bot_alias_token(t, &bot_aliases_lower))
            .map(String::from)
            .collect();
        let mut scored: Vec<(i64, MemoryEpisodeRecord)> = Vec::new();
        for row in rows {
            let ep = row?;
            let mut hits = 0i64;
            let mut seen_kw: HashSet<String> = HashSet::new();
            for tok in split_tokens(&ep.keywords) {
                let low = tok.to_lowercase();
                if is_bot_alias_token(&low, &bot_aliases_lower) || !seen_kw.insert(low.clone()) {
                    continue;
                }
                if keyword_matches_query(&query_lower, &low) {
                    hits += 2;
                }
            }
            if hits == 0 && !query_tokens.is_empty() {
                let sum_lower = ep.summary.to_lowercase();
                for qt in &query_tokens {
                    if qt.chars().count() >= 2 && keyword_matches_query(&sum_lower, qt) {
                        hits += 1;
                    }
                }
            }
            if hits > 0 {
                scored.push((hits, ep));
            }
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.id.cmp(&a.1.id)));
        scored.truncate(limit);
        Ok(scored.into_iter().map(|(_, ep)| ep).collect())
    }

    pub fn get_context_state(&self, scope: &str) -> Result<ContextWindowState, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let row = conn
            .query_row(
                "SELECT window_start_id, episode_cursor_id, bot_self_cursor_id, updated_ts
                 FROM group_context_state WHERE scope = ?1",
                params![scope],
                |r| {
                    Ok(ContextWindowState {
                        scope: scope.to_string(),
                        window_start_id: r.get(0)?,
                        episode_cursor_id: r.get(1)?,
                        bot_self_cursor_id: r.get(2)?,
                        updated_ts: r.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or(ContextWindowState {
            scope: scope.to_string(),
            ..Default::default()
        }))
    }

    pub fn update_window_start_id(
        &self,
        scope: &str,
        window_start_id: i64,
        now_ts: i64,
    ) -> Result<(), StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        conn.execute(
            "INSERT INTO group_context_state (scope, window_start_id, episode_cursor_id, bot_self_cursor_id, updated_ts)
             VALUES (?1, ?2, 0, 0, ?3)
             ON CONFLICT(scope) DO UPDATE SET
               window_start_id = MAX(group_context_state.window_start_id, excluded.window_start_id),
               updated_ts = excluded.updated_ts",
            params![scope, window_start_id, now_ts],
        )?;
        Ok(())
    }

    /// 冷升级锚定边界：若 `group_context_state` 尚未初始化（`window_start_id == 0`），
    /// 原子写入 `window_start_id = start_id` 与 `episode_cursor_id = start_id - 1`，
    /// 防止重启漂移与升级后首次裁切倒翻升级前上百条陈年旧消息造成失忆黑洞。
    pub fn init_context_window_if_unset(
        &self,
        scope: &str,
        start_id: i64,
        now_ts: i64,
    ) -> Result<(), StoreError> {
        if start_id <= 0 {
            return Ok(());
        }
        let cursor_anchor = start_id.saturating_sub(1);
        let conn = lock_unpoisoned(&self.conn);
        conn.execute(
            "INSERT INTO group_context_state (scope, window_start_id, episode_cursor_id, bot_self_cursor_id, updated_ts)
             VALUES (?1, ?2, ?3, 0, ?4)
             ON CONFLICT(scope) DO UPDATE SET
               window_start_id = CASE WHEN group_context_state.window_start_id <= 0 THEN excluded.window_start_id ELSE group_context_state.window_start_id END,
               episode_cursor_id = CASE WHEN group_context_state.window_start_id <= 0 AND group_context_state.episode_cursor_id <= 0 THEN excluded.episode_cursor_id ELSE group_context_state.episode_cursor_id END,
               updated_ts = excluded.updated_ts",
            params![scope, start_id, cursor_anchor, now_ts],
        )?;
        Ok(())
    }

    pub fn count_episodes(&self, scope: &str) -> Result<u64, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let cnt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM memory_episodes WHERE scope = ?1",
            params![scope],
            |r| r.get(0),
        )?;
        Ok(cnt.max(0) as u64)
    }

    /// 格式化情景胶囊列表为严格 ASC 排布的紧凑文本块（适合冻结进 Layer 1 吃满 KV Cache）。
    pub fn format_episodes_block(
        &self,
        episodes: &[MemoryEpisodeRecord],
        header: &str,
    ) -> Option<String> {
        if episodes.is_empty() {
            return None;
        }
        let offset = local_fixed_offset(self.tz_offset_hours);
        let mut lines = Vec::with_capacity(episodes.len() + 1);
        lines.push(header.to_string());
        for ep in episodes {
            let ts_label = match offset.timestamp_opt(ep.end_ts, 0).single() {
                Some(dt) => dt.format("%m-%d %H:%M").to_string(),
                None => "--/-- --:--".to_string(),
            };
            lines.push(format!("- [{ts_label}] {}", ep.summary));
        }
        Some(lines.join("\n"))
    }
}

fn map_episode_row(r: &rusqlite::Row<'_>) -> Result<MemoryEpisodeRecord, rusqlite::Error> {
    Ok(MemoryEpisodeRecord {
        id: r.get(0)?,
        scope: r.get(1)?,
        start_ts: r.get(2)?,
        end_ts: r.get(3)?,
        source_end_msg_id: r.get(4)?,
        summary: r.get(5)?,
        keywords: r.get(6)?,
        created_ts: r.get(7)?,
    })
}
