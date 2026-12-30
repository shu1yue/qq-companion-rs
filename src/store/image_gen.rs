use super::quota::{dec_counter_tx, inc_counter_tx, restore_cooldown_tx};
use super::{Store, StoreError};
use crate::util::lock_unpoisoned;
use rusqlite::{params, OptionalExtension, TransactionBehavior};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageGenReserveGuard {
    pub cooldown_key: String,
    pub reserve_ts: i64,
    pub prev_cooldown_ts: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageGenReserveOutcome {
    Reserved(ImageGenReserveGuard),
    DailyLimitReached { used: u64, limit: u64 },
    CooldownActive { remaining_secs: i64 },
}

impl Store {
    /// 原子检查并预占每日生图配额（全站共享硬顶）与单人冷却；
    /// 仅在私聊且发信人为主人时跳过单人冷却，但仍严格遵守每日张数硬顶防预算超支。
    pub fn try_reserve_image_gen_slot(
        &self,
        scope: &str,
        sender_id: &str,
        bypass_user_cooldown: bool,
        daily_limit: u64,
        cooldown_secs: i64,
        now_ts: i64,
    ) -> Result<ImageGenReserveOutcome, StoreError> {
        if daily_limit == 0 {
            return Ok(ImageGenReserveOutcome::DailyLimitReached { used: 0, limit: 0 });
        }
        let day = self.day_key(now_ts);
        let cd_key = format!("image_gen:{scope}:{sender_id}");
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let used: u64 = tx
            .query_row(
                "SELECT value FROM daily_counters WHERE day_key = ?1 AND counter_key = 'image_gen_calls'",
                params![&day],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0)
            .max(0) as u64;
        if used >= daily_limit {
            tx.commit()?;
            return Ok(ImageGenReserveOutcome::DailyLimitReached {
                used,
                limit: daily_limit,
            });
        }

        let prev_cooldown_ts: Option<i64> = tx
            .query_row(
                "SELECT last_ts FROM cooldowns WHERE cooldown_key = ?1",
                params![&cd_key],
                |r| r.get(0),
            )
            .optional()?;
        if !bypass_user_cooldown && cooldown_secs > 0 {
            if let Some(last_ts) = prev_cooldown_ts {
                let elapsed = now_ts.saturating_sub(last_ts);
                if elapsed < cooldown_secs {
                    tx.commit()?;
                    return Ok(ImageGenReserveOutcome::CooldownActive {
                        remaining_secs: cooldown_secs - elapsed,
                    });
                }
            }
        }

        inc_counter_tx(&tx, &day, "image_gen_calls", 1)?;
        tx.execute(
            "INSERT INTO cooldowns (cooldown_key, last_ts) VALUES (?1, ?2)
             ON CONFLICT(cooldown_key) DO UPDATE SET last_ts = excluded.last_ts",
            params![&cd_key, now_ts],
        )?;
        tx.commit()?;
        Ok(ImageGenReserveOutcome::Reserved(ImageGenReserveGuard {
            cooldown_key: cd_key,
            reserve_ts: now_ts,
            prev_cooldown_ts,
        }))
    }

    /// 生图接口报错、风控拒答或外发失败时退还当日配额并还原旧冷却时间戳。
    pub fn refund_image_gen_slot(&self, guard: &ImageGenReserveGuard) -> Result<(), StoreError> {
        let day = self.day_key(guard.reserve_ts);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        dec_counter_tx(&tx, &day, "image_gen_calls", 1)?;
        restore_cooldown_tx(&tx, &guard.cooldown_key, guard.prev_cooldown_ts)?;
        tx.commit()?;
        Ok(())
    }
}
