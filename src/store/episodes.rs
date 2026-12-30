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

    /// 读取当前作用域最近一条阶段胶囊的关键词（供下一批热窗溢出折叠作跨段只读主题锚点，防跨窗猜错作品名）。
    pub fn latest_episode_keywords(&self, scope: &str) -> Option<String> {
        let conn = lock_unpoisoned(&self.conn);
        conn.query_row(
            "SELECT keywords FROM memory_episodes WHERE scope = ?1 AND TRIM(keywords) != '' ORDER BY id DESC LIMIT 1",
            params![scope],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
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

    /// 对超过常驻窗口的归档历史情景胶囊按关键词动态召回（自动跳过机器人别名与高频虚词防误触发风暴）：
    /// 1) 完整关键词精确命中（+4）；
    /// 2) 3~8 字纯中文复合关键词（如“代吃蛋糕”“汕头早餐”）额外拆分首尾 2 字核心词元做兜底命中（+2），
    ///    解决用户聊“蛋糕”却漏召回“代吃蛋糕”胶囊的问题；
    /// 3) 关键词未命中时按标点/换行切分查询短语去匹配胶囊摘要（+1）。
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
        // 仅在 SQLite 连接锁内拉取候选行，随后立即释放锁再执行分词、打分与排序（避免阻塞并发入站写库）
        let candidates: Vec<MemoryEpisodeRecord> = {
            let conn = lock_unpoisoned(&self.conn);
            let mut stmt = conn.prepare(
                "SELECT id, scope, start_ts, end_ts, source_end_msg_id, summary, keywords, created_ts
                 FROM memory_episodes
                 WHERE scope = ?1 AND id < ?2
                 ORDER BY id DESC
                 LIMIT 400",
            )?;
            let rows = stmt.query_map(params![scope, before_id], map_episode_row)?;
            let mut list = Vec::new();
            for row in rows {
                list.push(row?);
            }
            list
        };
        let query_tokens: Vec<String> = split_query_clauses(&query_lower)
            .into_iter()
            .filter(|t| {
                let len = t.chars().count();
                (2..=12).contains(&len)
                    && !is_bot_alias_token(t, &bot_aliases_lower)
                    && !is_cjk_recall_stopword(t)
            })
            .map(String::from)
            .collect();
        let mut scored: Vec<(i64, MemoryEpisodeRecord)> = Vec::new();
        for ep in candidates {
            let mut hits = 0i64;
            let mut seen_kw: HashSet<String> = HashSet::new();
            for tok in split_tokens(&ep.keywords) {
                let low = tok.to_lowercase();
                if is_bot_alias_token(&low, &bot_aliases_lower)
                    || is_cjk_recall_stopword(&low)
                    || !seen_kw.insert(low.clone())
                {
                    continue;
                }
                if keyword_matches_query(&query_lower, &low) {
                    hits += 4;
                    continue;
                }
                for sub in extract_compound_cjk_subterms(&low) {
                    if !is_bot_alias_token(&sub, &bot_aliases_lower)
                        && !is_cjk_recall_stopword(&sub)
                        && keyword_matches_query(&query_lower, &sub)
                    {
                        hits += 2;
                        break;
                    }
                }
            }
            if hits == 0 && !query_tokens.is_empty() {
                let sum_lower = ep.summary.to_lowercase();
                for qt in &query_tokens {
                    if keyword_matches_query(&sum_lower, qt) {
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

const CJK_RECALL_STOPWORDS: &[&str] = &[
    "闲聊", "吐槽", "调侃", "互怼", "玩梗", "水贴", "日常", "讨论", "话题", "群友", "自己",
    "今天", "昨天", "昨晚", "明天", "没有", "什么", "这个", "那个", "可以", "因为", "所以",
    "问题", "大家", "感觉", "其实", "觉得", "一下", "一个", "不是", "还是", "但是", "如果",
    "然后", "已经", "就是", "怎么", "应该", "时候", "现在", "我们", "你们", "他们", "表示",
    "认为", "指出", "提及", "分享", "询问", "确认", "结论", "内容", "聊天", "回复", "记录",
    "相关", "其他", "或者", "而且", "确实", "真的", "非常", "比较", "一般", "主要", "具体",
    "进行", "发生", "出现", "导致", "引发",
];

fn is_cjk_char(c: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&c)
}

fn is_cjk_recall_stopword(tok: &str) -> bool {
    CJK_RECALL_STOPWORDS.contains(&tok)
}

/// 从 3~8 字纯中文复合关键词中提取首尾 2 字核心词元（如 `代吃蛋糕` -> `["代吃", "蛋糕"]`、`阿萨姆奶茶` -> `["阿萨", "奶茶"]`）
fn extract_compound_cjk_subterms(kw_lower: &str) -> Vec<String> {
    let chars: Vec<char> = kw_lower.chars().collect();
    if chars.len() < 3 || chars.len() > 8 || !chars.iter().all(|c| is_cjk_char(*c)) {
        return Vec::new();
    }
    let head: String = chars[..2].iter().collect();
    let tail: String = chars[chars.len() - 2..].iter().collect();
    if head == tail {
        vec![head]
    } else {
        vec![head, tail]
    }
}

fn split_query_clauses(raw: &str) -> Vec<&str> {
    raw.split([
        ',', '，', '、', '/', '|', ' ', '\t', '\n', '\r', ';', '；', ':', '：', '。', '！', '？',
        '!', '?', '（', '）', '(', ')', '“', '”', '"', '「', '」', '《', '》', '…',
    ])
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn recall_archived_episodes_hits_compound_cjk_keywords_and_multiline_clauses() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("ep.db"), 8).unwrap();
        let scope = "group_100";
        store
            .append_memory_episode(
                scope,
                1000,
                1100,
                10,
                "小星主张甜食无国界并提议让阿明代吃蛋糕以解馋。",
                "甜食, 代吃蛋糕, 阿明",
                1100,
            )
            .unwrap();
        store
            .append_memory_episode(
                scope,
                1200,
                1300,
                20,
                "大家日常闲聊吐槽天气与上班，无实质结论。",
                "日常吐槽, 闲聊, 天气",
                1300,
            )
            .unwrap();
        store
            .append_memory_episode(
                scope,
                1400,
                1500,
                30,
                "群友分享精品手冲咖啡与黑森林蛋糕做法。",
                "手冲咖啡, 蛋糕",
                1500,
            )
            .unwrap();

        let aliases = vec!["小星".to_string(), "星澜".to_string()];

        // 1) 聊“蛋糕”时，完整关键词 `蛋糕` (+4) 排第一，复合词 `代吃蛋糕` (+2) 也能稳稳召回！
        let recalled = store
            .recall_archived_episodes(scope, "你昨晚22点20分\n不是说想吃蛋糕吗？", 99, 3, &aliases)
            .unwrap();
        assert_eq!(recalled.len(), 2);
        assert!(recalled[0].summary.contains("黑森林蛋糕"));
        assert!(recalled[1].summary.contains("代吃蛋糕"));

        // 2) 高频虚词（闲聊/吐槽）与机器人别名不应误召回无关水贴胶囊
        let noisy = store
            .recall_archived_episodes(scope, "小星今天又在闲聊吐槽大家了", 99, 3, &aliases)
            .unwrap();
        assert!(noisy.is_empty());

        // 3) 跨行标点短句（\n 分隔）能通过 summary 兜底召回
        let multiline = store
            .recall_archived_episodes(scope, "昨晚的事\n黑森林？", 99, 3, &aliases)
            .unwrap();
        assert_eq!(multiline.len(), 1);
        assert!(multiline[0].summary.contains("黑森林蛋糕"));
    }
}
