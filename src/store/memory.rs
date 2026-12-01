use super::memory_match::{
    find_near_duplicate_note_row, merge_csv_tokens, truncate_profile_summary,
};
use super::{Store, StoreError};
use crate::util::{lock_unpoisoned, truncate_chars};
use rusqlite::{params, OptionalExtension, TransactionBehavior};

#[derive(Debug, Clone, Default)]
pub struct RecalledMemorySplit {
    /// 高度稳定、固定排序的常驻群友档案 + 核心群梗（Layer 1a），挂 1h 显式缓存吃满 KV Cache，绝不被胶囊折叠打碎
    pub static_prefix_block: Option<String>,
    /// 近期阶段记忆胶囊（Layer 1b），随热窗裁切递增，置于 1h 断点之后避免重复 2x 写入加价
    pub episodes_prefix_block: Option<String>,
    /// 本轮按关键词动态命中的补充笔记与归档事件回忆，挂载在动态上下文区，绝不污染静态前缀缓存
    pub dynamic_notes_block: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MemoryProfileRecord {
    pub scope: String,
    pub user_id: String,
    pub display_name: String,
    pub aliases: String,
    pub summary: String,
    pub updated_ts: i64,
}

#[derive(Debug, Clone)]
pub struct MemoryNoteRecord {
    pub scope: String,
    pub topic_key: String,
    pub content: String,
    pub keywords: String,
    pub importance: i64,
    pub updated_ts: i64,
}

#[derive(Debug, Clone, Default)]
pub struct MemoryDistillState {
    pub scope: String,
    pub last_msg_id: i64,
    pub pending_count: usize,
    pub last_distill_ts: i64,
}

impl Store {
    /// 按「会话作用域 + QQ号」写入或原地合并更新群友人物档案（永久存储，严格物理隔离）。
    pub fn upsert_memory_profile(&self, scope: &str, user_id: &str, display_name: &str, aliases: &str, summary: &str, now_ts: i64) -> Result<bool, StoreError> {
        self.upsert_memory_profile_inner(scope, user_id, display_name, aliases, summary, now_ts, false)
    }

    /// 以全量清洗后的外号集合覆盖写入档案（供蒸馏护栏清除历史残留脏外号）。
    pub fn upsert_memory_profile_replacing_aliases(&self, scope: &str, user_id: &str, display_name: &str, sanitized_aliases: &str, summary: &str, now_ts: i64) -> Result<bool, StoreError> {
        self.upsert_memory_profile_inner(scope, user_id, display_name, sanitized_aliases, summary, now_ts, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_memory_profile_inner(&self, scope: &str, user_id: &str, display_name: &str, aliases: &str, summary: &str, now_ts: i64, replace_aliases: bool) -> Result<bool, StoreError> {
        let (clean_uid, clean_name, clean_summary) = (user_id.trim(), display_name.trim(), summary.trim());
        if clean_uid.is_empty() || (!replace_aliases && clean_summary.is_empty() && aliases.trim().is_empty()) {
            return Ok(false);
        }
        let conn = lock_unpoisoned(&self.conn);
        let existing: Option<(String, String, String)> = conn
            .query_row(
                "SELECT display_name, aliases, summary FROM memory_profiles WHERE scope = ?1 AND user_id = ?2",
                params![scope, clean_uid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let (final_name, final_aliases, final_summary) = if let Some((old_name, old_aliases, old_summary)) = existing {
            let name = if clean_name.is_empty() { old_name.clone() } else { clean_name.to_string() };
            let merged_aliases = if replace_aliases { merge_csv_tokens("", aliases) } else { merge_csv_tokens(&old_aliases, aliases) };
            let merged_summary = if clean_summary.is_empty() { old_summary.clone() } else { truncate_profile_summary(clean_summary, 220) };
            if name == old_name && merged_aliases == old_aliases && merged_summary == old_summary {
                return Ok(false);
            }
            (name, merged_aliases, merged_summary)
        } else {
            if clean_summary.is_empty() && aliases.trim().is_empty() {
                return Ok(false);
            }
            (if clean_name.is_empty() { clean_uid.to_string() } else { clean_name.to_string() }, merge_csv_tokens("", aliases), truncate_profile_summary(clean_summary, 220))
        };
        conn.execute(
            "INSERT INTO memory_profiles (scope, user_id, display_name, aliases, summary, updated_ts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(scope, user_id) DO UPDATE SET
               display_name = excluded.display_name, aliases = excluded.aliases,
               summary = excluded.summary, updated_ts = excluded.updated_ts",
            params![scope, clean_uid, final_name, final_aliases, final_summary, now_ts],
        )?;
        Ok(true)
    }

    /// 按「会话作用域 + topic_key」写入或更新长期记忆笔记（永久保存，绝不自动 TTL 删除）。
    pub fn upsert_memory_note(
        &self,
        scope: &str,
        topic_key: &str,
        content: &str,
        keywords: &str,
        importance: i64,
        now_ts: i64,
    ) -> Result<bool, StoreError> {
        self.upsert_memory_note_with_effective_imp(
            scope, topic_key, content, keywords, importance, now_ts,
        )
        .map(|(changed, _)| changed)
    }

    pub fn upsert_memory_note_with_effective_imp(
        &self,
        scope: &str,
        topic_key: &str,
        content: &str,
        keywords: &str,
        importance: i64,
        now_ts: i64,
    ) -> Result<(bool, i64), StoreError> {
        let clean_key = topic_key.trim();
        let clean_content = content.trim();
        if clean_key.is_empty() || clean_content.is_empty() {
            return Ok((false, 0));
        }
        let clamped_imp = importance.clamp(1, 5);
        let bounded_content = truncate_chars(clean_content, 260);
        let conn = lock_unpoisoned(&self.conn);
        let mut target_key = clean_key.to_string();
        let mut existing: Option<(String, String, i64)> = conn
            .query_row(
                "SELECT content, keywords, importance FROM memory_notes WHERE scope = ?1 AND topic_key = ?2",
                params![scope, &target_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if existing.is_none() {
            if let Some((old_key, old_content, old_kw, old_imp)) =
                find_near_duplicate_note_row(&conn, scope, clean_key, &bounded_content)?
            {
                if bounded_content.chars().count() <= old_content.chars().count() {
                    return Ok((false, old_imp));
                }
                target_key = old_key;
                existing = Some((old_content, old_kw, old_imp));
            }
        }
        let (final_kw, final_imp) = if let Some((old_content, old_kw, old_imp)) = existing {
            let merged_kw = merge_csv_tokens(&old_kw, keywords);
            let eff_imp = old_imp.max(clamped_imp);
            if bounded_content == old_content && merged_kw == old_kw && eff_imp == old_imp {
                return Ok((false, eff_imp));
            }
            (merged_kw, eff_imp)
        } else {
            (merge_csv_tokens("", keywords), clamped_imp)
        };
        conn.execute(
            "INSERT INTO memory_notes (scope, topic_key, content, keywords, importance, created_ts, updated_ts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT(scope, topic_key) DO UPDATE SET
               content = excluded.content,
               keywords = excluded.keywords,
               importance = MAX(memory_notes.importance, excluded.importance),
               updated_ts = excluded.updated_ts",
            params![scope, &target_key, bounded_content, final_kw, final_imp, now_ts],
        )?;
        Ok((true, final_imp))
    }

    /// 供深度重炼原子覆写指定 `topic_key` 的笔记（跳过近重复长度拦截，绝不先删后插导致丢失）。
    pub fn replace_memory_note(
        &self,
        scope: &str,
        topic_key: &str,
        content: &str,
        keywords: &str,
        importance: i64,
        now_ts: i64,
    ) -> Result<bool, StoreError> {
        let clean_key = topic_key.trim();
        let clean_content = content.trim();
        if clean_key.is_empty() || clean_content.is_empty() {
            return Ok(false);
        }
        let clamped_imp = importance.clamp(1, 5);
        let bounded_content = truncate_chars(clean_content, 260);
        let clean_kw = merge_csv_tokens("", keywords);
        let conn = lock_unpoisoned(&self.conn);
        conn.execute(
            "INSERT INTO memory_notes (scope, topic_key, content, keywords, importance, created_ts, updated_ts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT(scope, topic_key) DO UPDATE SET
               content = excluded.content,
               keywords = excluded.keywords,
               importance = excluded.importance,
               updated_ts = excluded.updated_ts",
            params![scope, clean_key, bounded_content, clean_kw, clamped_imp, now_ts],
        )?;
        Ok(true)
    }

    /// 供深度重炼/去重合并清理指定作用域下的冗余或错误笔记键。
    pub fn delete_memory_note(&self, scope: &str, topic_key: &str) -> Result<bool, StoreError> {
        let clean_key = topic_key.trim();
        if clean_key.is_empty() {
            return Ok(false);
        }
        let conn = lock_unpoisoned(&self.conn);
        let affected = conn.execute(
            "DELETE FROM memory_notes WHERE scope = ?1 AND topic_key = ?2",
            params![scope, clean_key],
        )?;
        Ok(affected > 0)
    }

    pub fn get_profile_aliases(
        &self,
        scope: &str,
        user_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let val = conn
            .query_row(
                "SELECT aliases FROM memory_profiles WHERE scope = ?1 AND user_id = ?2",
                params![scope, user_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok(val
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()))
    }

    pub fn list_memory_profiles(&self, scope: &str) -> Result<Vec<MemoryProfileRecord>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT scope, user_id, display_name, aliases, summary, updated_ts
             FROM memory_profiles
             WHERE scope = ?1
             ORDER BY updated_ts DESC",
        )?;
        let rows = stmt.query_map(params![scope], map_profile)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn list_memory_profiles_by_uid_asc(
        &self,
        scope: &str,
        limit: usize,
    ) -> Result<Vec<MemoryProfileRecord>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT scope, user_id, display_name, aliases, summary, updated_ts
             FROM memory_profiles
             WHERE scope = ?1
             ORDER BY user_id ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![scope, limit.max(1) as i64], map_profile)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn list_memory_notes(&self, scope: &str) -> Result<Vec<MemoryNoteRecord>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT scope, topic_key, content, keywords, importance, updated_ts
             FROM memory_notes
             WHERE scope = ?1
             ORDER BY importance DESC, updated_ts DESC",
        )?;
        let rows = stmt.query_map(params![scope], map_note)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn list_core_notes_asc(
        &self,
        scope: &str,
        limit: usize,
    ) -> Result<Vec<MemoryNoteRecord>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT scope, topic_key, content, keywords, importance, updated_ts FROM (
                SELECT scope, topic_key, content, keywords, importance, updated_ts
                FROM memory_notes
                WHERE scope = ?1 AND importance >= 5
                ORDER BY updated_ts DESC
                LIMIT ?2
             ) ORDER BY topic_key ASC",
        )?;
        let rows = stmt.query_map(params![scope, limit.max(1) as i64], map_note)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn list_all_scope_notes(&self, scope: &str) -> Result<Vec<MemoryNoteRecord>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT scope, topic_key, content, keywords, importance, updated_ts
             FROM memory_notes
             WHERE scope = ?1
             ORDER BY importance DESC, updated_ts DESC",
        )?;
        let rows = stmt.query_map(params![scope], map_note)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn list_note_catalog_asc(
        &self,
        scope: &str,
        limit: usize,
    ) -> Result<Vec<(String, i64, String)>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT topic_key, importance, content FROM (
                SELECT topic_key, importance, content
                FROM memory_notes
                WHERE scope = ?1
                ORDER BY CASE WHEN importance >= 5 THEN 0 ELSE 1 END, updated_ts DESC
                LIMIT ?2
             ) ORDER BY topic_key ASC",
        )?;
        let rows = stmt.query_map(params![scope, limit.max(1) as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_memory_distill_state(&self, scope: &str) -> Result<MemoryDistillState, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let row = conn
            .query_row(
                "SELECT last_msg_id, pending_count, last_distill_ts FROM memory_distill_state WHERE scope = ?1",
                params![scope],
                |r| {
                    Ok(MemoryDistillState {
                        scope: scope.to_string(),
                        last_msg_id: r.get(0)?,
                        pending_count: r.get::<_, i64>(1)?.max(0) as usize,
                        last_distill_ts: r.get(2)?,
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or(MemoryDistillState {
            scope: scope.to_string(),
            last_msg_id: 0,
            pending_count: 0,
            last_distill_ts: 0,
        }))
    }

    pub fn increment_memory_pending(&self, scope: &str) -> Result<MemoryDistillState, StoreError> {
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO memory_distill_state (scope, last_msg_id, pending_count, last_distill_ts)
             VALUES (?1, 0, 1, 0)
             ON CONFLICT(scope) DO UPDATE SET pending_count = pending_count + 1",
            params![scope],
        )?;
        let state = tx.query_row(
            "SELECT last_msg_id, pending_count, last_distill_ts FROM memory_distill_state WHERE scope = ?1",
            params![scope],
            |r| {
                Ok(MemoryDistillState {
                    scope: scope.to_string(),
                    last_msg_id: r.get(0)?,
                    pending_count: r.get::<_, i64>(1)?.max(0) as usize,
                    last_distill_ts: r.get(2)?,
                })
            },
        )?;
        tx.commit()?;
        Ok(state)
    }

    /// 原子推进水位线 `last_msg_id` 并按实际已处理条数原地扣减 `pending_count`，
    /// 返回扣减后的真实残余计数（防止提炼在途期间新到的消息计数被旧快照覆盖归零）。
    pub fn advance_memory_distill_state_consumed(
        &self,
        scope: &str,
        new_last_msg_id: i64,
        consumed_count: usize,
        now_ts: i64,
    ) -> Result<usize, StoreError> {
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO memory_distill_state (scope, last_msg_id, pending_count, last_distill_ts)
             VALUES (?1, ?2, 0, ?4)
             ON CONFLICT(scope) DO UPDATE SET
               last_msg_id = MAX(memory_distill_state.last_msg_id, excluded.last_msg_id),
               pending_count = MAX(0, memory_distill_state.pending_count - ?3),
               last_distill_ts = excluded.last_distill_ts",
            params![scope, new_last_msg_id, consumed_count as i64, now_ts],
        )?;
        let remaining: i64 = tx.query_row(
            "SELECT pending_count FROM memory_distill_state WHERE scope = ?1",
            params![scope],
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok(remaining.max(0) as usize)
    }

    /// 提炼失败时仅推进冷却时间以防每条消息触发重试风暴，不推进 `last_msg_id` 避免丢消息。
    pub fn touch_memory_distill_backoff(&self, scope: &str, now_ts: i64) -> Result<(), StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        conn.execute(
            "INSERT INTO memory_distill_state (scope, last_msg_id, pending_count, last_distill_ts)
             VALUES (?1, 0, 0, ?2)
             ON CONFLICT(scope) DO UPDATE SET last_distill_ts = excluded.last_distill_ts",
            params![scope, now_ts],
        )?;
        Ok(())
    }

    /// 构建静态前缀记忆块：严格按 `user_id ASC` 排序的常驻群友档案 + 严格按 `topic_key ASC` 排序的核心常驻群梗（importance >= 5）
    pub fn build_static_memory_block(
        &self,
        scope: &str,
        max_static_profiles: usize,
    ) -> Result<Option<String>, StoreError> {
        Ok(self
            .build_static_memory_block_with_keys(scope, max_static_profiles)?
            .0)
    }

    pub fn build_static_memory_block_with_keys(
        &self,
        scope: &str,
        max_static_profiles: usize,
    ) -> Result<(Option<String>, std::collections::HashSet<String>), StoreError> {
        let mut profiles = {
            let conn = lock_unpoisoned(&self.conn);
            let mut stmt = conn.prepare(
                "SELECT scope, user_id, display_name, aliases, summary, updated_ts
                 FROM memory_profiles
                 WHERE scope = ?1
                 ORDER BY updated_ts DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![scope, max_static_profiles.max(1) as i64], map_profile)?;
            let mut list = Vec::new();
            for r in rows {
                list.push(r?);
            }
            list
        };
        profiles.sort_by(|a, b| a.user_id.cmp(&b.user_id));

        let core_notes = self.list_core_notes_asc(scope, 14)?;
        let core_keys: std::collections::HashSet<String> =
            core_notes.iter().map(|n| n.topic_key.clone()).collect();
        let block = super::memory_match::format_static_memory_lines(scope, &profiles, &core_notes);
        Ok((block, core_keys))
    }

    pub fn recall_dynamic_notes(
        &self,
        scope: &str,
        query_text: &str,
        now_ts: i64,
        max_dynamic_notes: usize,
        bot_aliases: &[String],
    ) -> Result<Option<String>, StoreError> {
        let core_keys: std::collections::HashSet<String> = self
            .list_core_notes_asc(scope, 14)?
            .into_iter()
            .map(|n| n.topic_key)
            .collect();
        self.recall_dynamic_notes_excluding(
            scope,
            query_text,
            now_ts,
            max_dynamic_notes,
            bot_aliases,
            &core_keys,
        )
    }

    /// 动态关键词召回（排除已在 Layer 1 常驻的核心 `excluded_core_keys`）：
    /// 彻底修复超过 14 条后的 `importance = 5` 核心笔记永远失联的黑洞问题。
    pub fn recall_dynamic_notes_excluding(
        &self,
        scope: &str,
        query_text: &str,
        now_ts: i64,
        max_dynamic_notes: usize,
        bot_aliases: &[String],
        excluded_core_keys: &std::collections::HashSet<String>,
    ) -> Result<Option<String>, StoreError> {
        if max_dynamic_notes == 0 {
            return Ok(None);
        }
        let notes: Vec<MemoryNoteRecord> = self
            .list_all_scope_notes(scope)?
            .into_iter()
            .filter(|n| !excluded_core_keys.contains(&n.topic_key))
            .collect();
        if notes.is_empty() {
            return Ok(None);
        }
        Ok(super::memory_match::score_and_format_dynamic_notes(
            &notes,
            query_text,
            now_ts,
            max_dynamic_notes,
            bot_aliases,
        ))
    }

    pub fn recall_memory_split(
        &self,
        scope: &str,
        query_text: &str,
        now_ts: i64,
        max_static_profiles: usize,
        max_dynamic_notes: usize,
        bot_aliases: &[String],
    ) -> Result<RecalledMemorySplit, StoreError> {
        let static_prefix_block = self.build_static_memory_block(scope, max_static_profiles)?;
        let dynamic_notes_block = self.recall_dynamic_notes(
            scope,
            query_text,
            now_ts,
            max_dynamic_notes,
            bot_aliases,
        )?;
        Ok(RecalledMemorySplit {
            static_prefix_block,
            episodes_prefix_block: None,
            dynamic_notes_block,
        })
    }

    pub fn format_existing_profiles_for_distill(&self, scope: &str) -> String {
        super::memory_match::format_existing_profiles_for_distill(self, scope)
    }
}

fn map_profile(r: &rusqlite::Row<'_>) -> Result<MemoryProfileRecord, rusqlite::Error> {
    Ok(MemoryProfileRecord {
        scope: r.get(0)?,
        user_id: r.get(1)?,
        display_name: r.get(2)?,
        aliases: r.get(3)?,
        summary: r.get(4)?,
        updated_ts: r.get(5)?,
    })
}

fn map_note(r: &rusqlite::Row<'_>) -> Result<MemoryNoteRecord, rusqlite::Error> {
    Ok(MemoryNoteRecord {
        scope: r.get(0)?,
        topic_key: r.get(1)?,
        content: r.get(2)?,
        keywords: r.get(3)?,
        importance: r.get(4)?,
        updated_ts: r.get(5)?,
    })
}
