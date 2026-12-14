use super::memory_match::{
    find_near_duplicate_note_row, merge_csv_tokens, truncate_chars_clean_boundary,
    truncate_profile_summary,
};
use super::relations::{upsert_relation_on_conn, RelationUpsertInput};
use super::{Store, StoreError};
use crate::util::lock_unpoisoned;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

#[derive(Debug, Clone)]
pub struct MemoryProfileWrite {
    pub user_id: String,
    pub display_name: String,
    pub aliases: String,
    pub summary: String,
    pub replace_aliases: bool,
}

#[derive(Debug, Clone)]
pub struct MemoryNoteWrite {
    pub topic_key: String,
    pub content: String,
    pub keywords: String,
    pub importance: i64,
}

#[derive(Debug, Clone)]
pub struct MemoryRelationWrite {
    pub node_a: String,
    pub node_b: String,
    pub target_strength: f64,
    pub target_warmth: f64,
    pub target_dominance: f64,
    pub contract: String,
    pub note: String,
}

#[derive(Debug, Clone)]
pub struct DistillCommitPlan {
    pub profiles: Vec<MemoryProfileWrite>,
    pub notes: Vec<MemoryNoteWrite>,
    pub relations: Vec<MemoryRelationWrite>,
    pub new_last_msg_id: i64,
    pub consumed_count: usize,
    pub now_ts: i64,
}

#[derive(Debug, Clone, Default)]
pub struct DistillCommitSummary {
    pub profiles_saved: usize,
    pub notes_saved: usize,
    pub relations_saved: usize,
    pub static_changed: bool,
    pub remaining_pending: usize,
}

#[derive(Debug, Clone)]
pub struct DeepRedistillCommitPlan {
    pub profiles: Vec<MemoryProfileWrite>,
    pub replace_notes: Vec<MemoryNoteWrite>,
    pub delete_note_keys: Vec<String>,
    pub now_ts: i64,
}

#[derive(Debug, Clone, Default)]
pub struct DeepRedistillCommitSummary {
    pub profiles_updated: usize,
    pub notes_updated: usize,
    pub notes_deleted: usize,
}

pub(super) fn upsert_profile_on_conn(
    conn: &Connection,
    scope: &str,
    write: &MemoryProfileWrite,
    now_ts: i64,
) -> Result<bool, StoreError> {
    let (clean_uid, clean_name, clean_summary) = (
        write.user_id.trim(),
        write.display_name.trim(),
        write.summary.trim(),
    );
    if clean_uid.is_empty()
        || (!write.replace_aliases && clean_summary.is_empty() && write.aliases.trim().is_empty())
    {
        return Ok(false);
    }
    let existing: Option<(String, String, String)> = conn
        .query_row(
            "SELECT display_name, aliases, summary FROM memory_profiles WHERE scope = ?1 AND user_id = ?2",
            params![scope, clean_uid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let (final_name, final_aliases, final_summary) =
        if let Some((old_name, old_aliases, old_summary)) = existing {
            let name = if clean_name.is_empty() {
                old_name.clone()
            } else {
                clean_name.to_string()
            };
            let merged_aliases = if write.replace_aliases {
                merge_csv_tokens("", &write.aliases)
            } else {
                merge_csv_tokens(&old_aliases, &write.aliases)
            };
            let merged_summary = if clean_summary.is_empty() {
                old_summary.clone()
            } else {
                truncate_profile_summary(clean_summary, 220)
            };
            if name == old_name && merged_aliases == old_aliases && merged_summary == old_summary {
                return Ok(false);
            }
            (name, merged_aliases, merged_summary)
        } else {
            if clean_summary.is_empty() && write.aliases.trim().is_empty() {
                return Ok(false);
            }
            (
                if clean_name.is_empty() {
                    clean_uid.to_string()
                } else {
                    clean_name.to_string()
                },
                merge_csv_tokens("", &write.aliases),
                truncate_profile_summary(clean_summary, 220),
            )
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

pub(super) fn upsert_note_on_conn(
    conn: &Connection,
    scope: &str,
    write: &MemoryNoteWrite,
    now_ts: i64,
) -> Result<(bool, i64), StoreError> {
    let clean_key = write.topic_key.trim();
    let clean_content = write.content.trim();
    if clean_key.is_empty() || clean_content.is_empty() {
        return Ok((false, 0));
    }
    let clamped_imp = write.importance.clamp(1, 5);
    let bounded_content = truncate_chars_clean_boundary(clean_content, 260);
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
            find_near_duplicate_note_row(conn, scope, clean_key, &bounded_content)?
        {
            if bounded_content.chars().count() <= old_content.chars().count() {
                return Ok((false, old_imp));
            }
            target_key = old_key;
            existing = Some((old_content, old_kw, old_imp));
        }
    }
    let (final_kw, final_imp) = if let Some((old_content, old_kw, old_imp)) = existing {
        let merged_kw = merge_csv_tokens(&old_kw, &write.keywords);
        let eff_imp = old_imp.max(clamped_imp);
        if bounded_content == old_content && merged_kw == old_kw && eff_imp == old_imp {
            return Ok((false, eff_imp));
        }
        (merged_kw, eff_imp)
    } else {
        (merge_csv_tokens("", &write.keywords), clamped_imp)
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

pub(super) fn replace_note_on_conn(
    conn: &Connection,
    scope: &str,
    write: &MemoryNoteWrite,
    now_ts: i64,
) -> Result<bool, StoreError> {
    let clean_key = write.topic_key.trim();
    let clean_content = write.content.trim();
    if clean_key.is_empty() || clean_content.is_empty() {
        return Ok(false);
    }
    let clamped_imp = write.importance.clamp(1, 5);
    let bounded_content = truncate_chars_clean_boundary(clean_content, 260);
    let clean_kw = merge_csv_tokens("", &write.keywords);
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

pub(super) fn delete_note_on_conn(
    conn: &Connection,
    scope: &str,
    topic_key: &str,
) -> Result<bool, StoreError> {
    let clean_key = topic_key.trim();
    if clean_key.is_empty() {
        return Ok(false);
    }
    let affected = conn.execute(
        "DELETE FROM memory_notes WHERE scope = ?1 AND topic_key = ?2",
        params![scope, clean_key],
    )?;
    Ok(affected > 0)
}

impl Store {
    /// 常规长期记忆蒸馏原子提交：在单个 IMMEDIATE 事务中统一写入已校验的档案、笔记、关系边并推进游标，
    /// 任意一步出错整批回滚（绝不出现部分落盘却推进游标导致永久漏记，或写入成功游标失败导致关系重复加权）。
    pub fn commit_distilled_batch_atomic(
        &self,
        scope: &str,
        plan: &DistillCommitPlan,
    ) -> Result<DistillCommitSummary, StoreError> {
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut summary = DistillCommitSummary::default();

        for p in &plan.profiles {
            if upsert_profile_on_conn(&tx, scope, p, plan.now_ts)? {
                summary.profiles_saved += 1;
                summary.static_changed = true;
            }
        }
        for n in &plan.notes {
            let (changed, eff_imp) = upsert_note_on_conn(&tx, scope, n, plan.now_ts)?;
            if changed {
                summary.notes_saved += 1;
                if eff_imp >= 5 {
                    summary.static_changed = true;
                }
            }
        }
        for r in &plan.relations {
            let inp = RelationUpsertInput {
                scope,
                node_a: &r.node_a,
                node_b: &r.node_b,
                target_strength: r.target_strength,
                target_warmth: r.target_warmth,
                target_dominance: r.target_dominance,
                contract: &r.contract,
                note: &r.note,
                now_ts: plan.now_ts,
            };
            if upsert_relation_on_conn(&tx, inp)? {
                summary.relations_saved += 1;
            }
        }
        tx.execute(
            "INSERT INTO memory_distill_state (scope, last_msg_id, pending_count, last_distill_ts)
             VALUES (?1, ?2, 0, ?4)
             ON CONFLICT(scope) DO UPDATE SET
               last_msg_id = MAX(memory_distill_state.last_msg_id, excluded.last_msg_id),
               pending_count = MAX(0, memory_distill_state.pending_count - ?3),
               last_distill_ts = excluded.last_distill_ts",
            params![
                scope,
                plan.new_last_msg_id,
                plan.consumed_count as i64,
                plan.now_ts
            ],
        )?;
        let remaining: i64 = tx.query_row(
            "SELECT pending_count FROM memory_distill_state WHERE scope = ?1",
            params![scope],
            |r| r.get(0),
        )?;
        tx.commit()?;
        summary.remaining_pending = remaining.max(0) as usize;
        Ok(summary)
    }

    /// 深度记忆重炼原子提交：先替换/更新全部已校验的档案与新笔记，再清理冗余旧键，全部位于同一短事务内。
    pub fn commit_deep_redistill_atomic(
        &self,
        scope: &str,
        plan: &DeepRedistillCommitPlan,
    ) -> Result<DeepRedistillCommitSummary, StoreError> {
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut summary = DeepRedistillCommitSummary::default();

        for p in &plan.profiles {
            if upsert_profile_on_conn(&tx, scope, p, plan.now_ts)? {
                summary.profiles_updated += 1;
            }
        }
        for n in &plan.replace_notes {
            if replace_note_on_conn(&tx, scope, n, plan.now_ts)? {
                summary.notes_updated += 1;
            }
        }
        for del_key in &plan.delete_note_keys {
            if delete_note_on_conn(&tx, scope, del_key)? {
                summary.notes_deleted += 1;
            }
        }
        tx.commit()?;
        Ok(summary)
    }
}
