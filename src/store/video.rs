use super::quota::inc_counter_tx;
use super::{Store, StoreError};
use crate::util::{lock_unpoisoned, truncate_chars};
use rusqlite::{params, OptionalExtension, TransactionBehavior};

#[derive(Debug, Clone)]
pub struct CachedVideoNote {
    pub video_key: String,
    pub title: String,
    pub summary: String,
    pub updated_ts: i64,
}

impl Store {
    /// 读取有效期内的视频音画速记缓存（同一 B 站 BV/分P 或 QQ 小视频 7 天内免重复下载与 Omni 计费）
    pub fn get_cached_video_note(
        &self,
        video_key: &str,
        now_ts: i64,
        ttl_secs: i64,
    ) -> Result<Option<CachedVideoNote>, StoreError> {
        let key = video_key.trim();
        if key.is_empty() {
            return Ok(None);
        }
        let conn = lock_unpoisoned(&self.conn);
        let rec = conn
            .query_row(
                "SELECT video_key, title, summary, updated_ts
                 FROM video_cache
                 WHERE video_key = ?1",
                params![key],
                |r| {
                    Ok(CachedVideoNote {
                        video_key: r.get(0)?,
                        title: r.get(1)?,
                        summary: r.get(2)?,
                        updated_ts: r.get(3)?,
                    })
                },
            )
            .optional()?;
        if let Some(hit) = rec {
            if ttl_secs <= 0 || now_ts.saturating_sub(hit.updated_ts) <= ttl_secs {
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }

    /// 写入或刷新视频音画速记缓存
    pub fn upsert_cached_video_note(
        &self,
        video_key: &str,
        title: &str,
        summary: &str,
        now_ts: i64,
    ) -> Result<(), StoreError> {
        let key = video_key.trim();
        let clean_summary = summary.trim();
        if key.is_empty() || clean_summary.is_empty() {
            return Ok(());
        }
        let bounded_title = truncate_chars(title.trim(), 160);
        let bounded_summary = truncate_chars(clean_summary, 2200);
        let conn = lock_unpoisoned(&self.conn);
        conn.execute(
            "INSERT INTO video_cache (video_key, title, summary, updated_ts)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(video_key) DO UPDATE SET
               title = excluded.title,
               summary = excluded.summary,
               updated_ts = excluded.updated_ts",
            params![key, bounded_title, bounded_summary, now_ts],
        )?;
        Ok(())
    }

    /// 原子检查并预占每日 Omni 看视频调用配额
    pub fn try_reserve_video_slot(
        &self,
        daily_limit: u64,
        now_ts: i64,
    ) -> Result<bool, StoreError> {
        if daily_limit == 0 {
            return Ok(false);
        }
        let day = self.day_key(now_ts);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let used: i64 = tx
            .query_row(
                "SELECT value FROM daily_counters WHERE day_key = ?1 AND counter_key = 'video_relay_calls'",
                params![&day],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        if used.max(0) as u64 >= daily_limit {
            tx.commit()?;
            return Ok(false);
        }
        inc_counter_tx(&tx, &day, "video_relay_calls", 1)?;
        tx.commit()?;
        Ok(true)
    }

    /// 若视频下载或 Omni 调用失败，退还刚预占的每日看视频额度
    pub fn refund_video_slot(&self, now_ts: i64) -> Result<(), StoreError> {
        let day = self.day_key(now_ts);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        super::quota::dec_counter_tx(&tx, &day, "video_relay_calls", 1)?;
        tx.commit()?;
        Ok(())
    }
}
