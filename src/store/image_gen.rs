use super::quota::{dec_counter_tx, inc_counter_tx, restore_cooldown_tx};
use super::{Store, StoreError};
use crate::util::lock_unpoisoned;
use rusqlite::{params, OptionalExtension, TransactionBehavior};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageGenReserveGuard {
    pub cooldown_key: Option<String>,
    pub reserve_ts: i64,
    pub prev_cooldown_ts: Option<i64>,
    pub counted_public_quota: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageGenReserveOutcome {
    Reserved(ImageGenReserveGuard),
    DailyLimitReached { used: u64, limit: u64 },
    CooldownActive { remaining_secs: i64 },
}

impl Store {
    /// 原子检查并预占生图配额：
    /// - 主人（`is_owner=true`）在私聊与群聊均完全豁免单人冷却与每日张数上限，且不挤占其他群友的公用日上限，仅计入 `image_gen_calls` 账单统计；
    /// - 非主人受全站公用每日上限（`image_gen_public_calls < daily_limit`）与单人冷却约束。
    pub fn try_reserve_image_gen_slot(
        &self,
        scope: &str,
        sender_id: &str,
        is_owner: bool,
        daily_limit: u64,
        cooldown_secs: i64,
        now_ts: i64,
    ) -> Result<ImageGenReserveOutcome, StoreError> {
        let day = self.day_key(now_ts);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        if is_owner {
            inc_counter_tx(&tx, &day, "image_gen_calls", 1)?;
            tx.commit()?;
            return Ok(ImageGenReserveOutcome::Reserved(ImageGenReserveGuard {
                cooldown_key: None,
                reserve_ts: now_ts,
                prev_cooldown_ts: None,
                counted_public_quota: false,
            }));
        }

        if daily_limit == 0 {
            tx.commit()?;
            return Ok(ImageGenReserveOutcome::DailyLimitReached { used: 0, limit: 0 });
        }

        let public_used: u64 = tx
            .query_row(
                "SELECT value FROM daily_counters WHERE day_key = ?1 AND counter_key = 'image_gen_public_calls'",
                params![&day],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0)
            .max(0) as u64;
        if public_used >= daily_limit {
            tx.commit()?;
            return Ok(ImageGenReserveOutcome::DailyLimitReached {
                used: public_used,
                limit: daily_limit,
            });
        }

        let cd_key = format!("image_gen:{scope}:{sender_id}");
        let prev_cooldown_ts: Option<i64> = tx
            .query_row(
                "SELECT last_ts FROM cooldowns WHERE cooldown_key = ?1",
                params![&cd_key],
                |r| r.get(0),
            )
            .optional()?;
        if cooldown_secs > 0 {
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
        inc_counter_tx(&tx, &day, "image_gen_public_calls", 1)?;
        tx.execute(
            "INSERT INTO cooldowns (cooldown_key, last_ts) VALUES (?1, ?2)
             ON CONFLICT(cooldown_key) DO UPDATE SET last_ts = excluded.last_ts",
            params![&cd_key, now_ts],
        )?;
        tx.commit()?;
        Ok(ImageGenReserveOutcome::Reserved(ImageGenReserveGuard {
            cooldown_key: Some(cd_key),
            reserve_ts: now_ts,
            prev_cooldown_ts,
            counted_public_quota: true,
        }))
    }

    /// 生图接口报错、风控拒答或外发失败时退还当日配额并还原旧冷却时间戳。
    pub fn refund_image_gen_slot(&self, guard: &ImageGenReserveGuard) -> Result<(), StoreError> {
        let day = self.day_key(guard.reserve_ts);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        dec_counter_tx(&tx, &day, "image_gen_calls", 1)?;
        if guard.counted_public_quota {
            dec_counter_tx(&tx, &day, "image_gen_public_calls", 1)?;
        }
        if let Some(cd_key) = guard.cooldown_key.as_deref() {
            restore_cooldown_tx(&tx, cd_key, guard.prev_cooldown_ts)?;
        }
        tx.commit()?;
        Ok(())
    }
}
