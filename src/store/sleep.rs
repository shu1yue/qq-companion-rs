use super::{Store, StoreError};
use crate::util::lock_unpoisoned;
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};

/// 主人说「深睡」但未指定时长时的无限期深睡时长（365 天，实质上直等主人亲口喊醒）
pub const DEEP_SLEEP_INDEFINITE_SECS: i64 = 365 * 24 * 3600;
/// 剩余深睡时长超过此阈值（180 天）时在状态展示里显示“无限期（等待主人叫醒）”
pub const DEEP_SLEEP_INDEFINITE_THRESHOLD_SECS: i64 = 180 * 24 * 3600;

#[derive(Debug, Clone, Copy)]
pub struct SleepPolicy {
    pub stamina_max: f64,
    pub stamina_refill_secs: i64,
    pub overheat_window_secs: i64,
    pub overheat_chime_threshold: usize,
    pub light_sleep_min_secs: i64,
    pub light_sleep_max_secs: i64,
}

impl SleepPolicy {
    pub fn normalized(self) -> Self {
        let min_sleep = self.light_sleep_min_secs.max(60);
        let max_sleep = self.light_sleep_max_secs.max(min_sleep);
        Self {
            stamina_max: self.stamina_max.clamp(1.0, 50.0),
            stamina_refill_secs: self.stamina_refill_secs.max(60),
            overheat_window_secs: self.overheat_window_secs.max(60),
            overheat_chime_threshold: self.overheat_chime_threshold.max(2),
            light_sleep_min_secs: min_sleep,
            light_sleep_max_secs: max_sleep,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GroupSleepSnapshot {
    pub group_id: String,
    pub stamina: f64,
    pub stamina_max: f64,
    pub light_sleep_until_ts: i64,
    pub light_sleep_remaining_secs: i64,
    pub deep_sleep_until_ts: i64,
    pub deep_sleep_remaining_secs: i64,
    pub deep_sleep_by: String,
    pub recent_chimes_in_window: usize,
    pub overheat_threshold: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StaminaConsumeOutcome {
    Consumed { remaining_stamina: f64 },
    DeepSleeping { remaining_secs: i64 },
    LightSleeping { remaining_secs: i64 },
    DepletedEnteredLightSleep { sleep_secs: i64 },
}

#[derive(Debug, Clone)]
struct SleepRow {
    stamina: f64,
    last_refill_ts: i64,
    light_sleep_until_ts: i64,
    deep_sleep_until_ts: i64,
    deep_sleep_by: String,
    recent_chime_ts: Vec<i64>,
}

impl SleepRow {
    fn fresh(now_ts: i64, policy: SleepPolicy) -> Self {
        Self {
            stamina: policy.stamina_max,
            last_refill_ts: now_ts,
            light_sleep_until_ts: 0,
            deep_sleep_until_ts: 0,
            deep_sleep_by: String::new(),
            recent_chime_ts: Vec::new(),
        }
    }

    fn apply_refill(&mut self, now_ts: i64, policy: SleepPolicy) {
        if now_ts > self.last_refill_ts {
            let elapsed = (now_ts - self.last_refill_ts) as f64;
            let gained = elapsed / (policy.stamina_refill_secs as f64);
            self.stamina = (self.stamina + gained).min(policy.stamina_max);
            self.last_refill_ts = now_ts;
        } else if self.stamina > policy.stamina_max {
            self.stamina = policy.stamina_max;
        }
        if self.light_sleep_until_ts > 0 && now_ts >= self.light_sleep_until_ts {
            self.light_sleep_until_ts = 0;
        }
        if self.deep_sleep_until_ts > 0 && now_ts >= self.deep_sleep_until_ts {
            self.deep_sleep_until_ts = 0;
            self.deep_sleep_by.clear();
        }
        let cutoff = now_ts.saturating_sub(policy.overheat_window_secs);
        self.recent_chime_ts.retain(|&ts| ts >= cutoff);
    }

    fn to_snapshot(&self, group_id: &str, now_ts: i64, policy: SleepPolicy) -> GroupSleepSnapshot {
        GroupSleepSnapshot {
            group_id: group_id.to_string(),
            stamina: (self.stamina * 100.0).round() / 100.0,
            stamina_max: policy.stamina_max,
            light_sleep_until_ts: self.light_sleep_until_ts,
            light_sleep_remaining_secs: (self.light_sleep_until_ts - now_ts).max(0),
            deep_sleep_until_ts: self.deep_sleep_until_ts,
            deep_sleep_remaining_secs: (self.deep_sleep_until_ts - now_ts).max(0),
            deep_sleep_by: self.deep_sleep_by.clone(),
            recent_chimes_in_window: self.recent_chime_ts.len(),
            overheat_threshold: policy.overheat_chime_threshold,
        }
    }
}

fn load_sleep_row_tx(
    tx: &Transaction<'_>,
    group_id: &str,
    now_ts: i64,
    policy: SleepPolicy,
) -> Result<SleepRow, rusqlite::Error> {
    let existing: Option<SleepRow> = tx
        .query_row(
            "SELECT stamina, last_refill_ts, light_sleep_until_ts, deep_sleep_until_ts, deep_sleep_by, recent_chime_ts_json
             FROM group_sleep_state
             WHERE group_id = ?1",
            params![group_id],
            |r| {
                let raw_json: String = r.get(5)?;
                let recent_chime_ts: Vec<i64> =
                    serde_json::from_str(&raw_json).unwrap_or_default();
                Ok(SleepRow {
                    stamina: r.get(0)?,
                    last_refill_ts: r.get(1)?,
                    light_sleep_until_ts: r.get(2)?,
                    deep_sleep_until_ts: r.get(3)?,
                    deep_sleep_by: r.get(4)?,
                    recent_chime_ts,
                })
            },
        )
        .optional()?;

    let mut row = existing.unwrap_or_else(|| SleepRow::fresh(now_ts, policy));
    row.apply_refill(now_ts, policy);
    Ok(row)
}

fn save_sleep_row_tx(
    tx: &Transaction<'_>,
    group_id: &str,
    row: &SleepRow,
    now_ts: i64,
) -> Result<(), rusqlite::Error> {
    let recent_json =
        serde_json::to_string(&row.recent_chime_ts).unwrap_or_else(|_| "[]".to_string());
    tx.execute(
        "INSERT INTO group_sleep_state (
            group_id, stamina, last_refill_ts, light_sleep_until_ts,
            deep_sleep_until_ts, deep_sleep_by, recent_chime_ts_json, updated_ts
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(group_id) DO UPDATE SET
            stamina = excluded.stamina,
            last_refill_ts = excluded.last_refill_ts,
            light_sleep_until_ts = excluded.light_sleep_until_ts,
            deep_sleep_until_ts = excluded.deep_sleep_until_ts,
            deep_sleep_by = excluded.deep_sleep_by,
            recent_chime_ts_json = excluded.recent_chime_ts_json,
            updated_ts = excluded.updated_ts",
        params![
            group_id,
            row.stamina,
            row.last_refill_ts,
            row.light_sleep_until_ts,
            row.deep_sleep_until_ts,
            row.deep_sleep_by,
            recent_json,
            now_ts
        ],
    )?;
    Ok(())
}

pub(super) fn try_consume_random_stamina_tx(
    tx: &Transaction<'_>,
    group_id: &str,
    now_ts: i64,
    raw_policy: SleepPolicy,
) -> Result<StaminaConsumeOutcome, rusqlite::Error> {
    let policy = raw_policy.normalized();
    let mut row = load_sleep_row_tx(tx, group_id, now_ts, policy)?;
    if row.deep_sleep_until_ts > now_ts {
        return Ok(StaminaConsumeOutcome::DeepSleeping {
            remaining_secs: row.deep_sleep_until_ts - now_ts,
        });
    }
    if row.light_sleep_until_ts > now_ts {
        return Ok(StaminaConsumeOutcome::LightSleeping {
            remaining_secs: row.light_sleep_until_ts - now_ts,
        });
    }
    if row.stamina < 1.0 {
        // 仅按补满 1 格所需剩余时间进入浅睡，避免回蓝到 0.96 格时被重罚满额 25 分钟
        let needed_secs =
            ((1.0 - row.stamina).max(0.0) * (policy.stamina_refill_secs as f64)).ceil() as i64;
        let sleep_secs = needed_secs.clamp(60, policy.light_sleep_min_secs);
        row.light_sleep_until_ts = now_ts + sleep_secs;
        save_sleep_row_tx(tx, group_id, &row, now_ts)?;
        return Ok(StaminaConsumeOutcome::DepletedEnteredLightSleep { sleep_secs });
    }
    row.stamina = (row.stamina - 1.0).max(0.0);
    save_sleep_row_tx(tx, group_id, &row, now_ts)?;
    Ok(StaminaConsumeOutcome::Consumed {
        remaining_stamina: row.stamina,
    })
}

pub(super) fn refund_random_stamina_tx(
    tx: &Transaction<'_>,
    group_id: &str,
    now_ts: i64,
    raw_policy: SleepPolicy,
) -> Result<(), rusqlite::Error> {
    let policy = raw_policy.normalized();
    let mut row = load_sleep_row_tx(tx, group_id, now_ts, policy)?;
    row.stamina = (row.stamina + 1.0).min(policy.stamina_max);
    save_sleep_row_tx(tx, group_id, &row, now_ts)?;
    Ok(())
}

impl Store {
    pub fn refund_random_stamina(
        &self,
        group_id: &str,
        now_ts: i64,
        raw_policy: SleepPolicy,
    ) -> Result<(), StoreError> {
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        refund_random_stamina_tx(&tx, group_id, now_ts, raw_policy)?;
        tx.commit()?;
        Ok(())
    }

    pub fn is_group_deep_sleeping(&self, group_id: &str, now_ts: i64) -> Result<bool, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let until: Option<i64> = conn
            .query_row(
                "SELECT deep_sleep_until_ts FROM group_sleep_state WHERE group_id = ?1",
                params![group_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(until.map(|u| u > now_ts).unwrap_or(false))
    }

    pub fn is_group_light_sleeping(&self, group_id: &str, now_ts: i64) -> Result<bool, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let until: Option<i64> = conn
            .query_row(
                "SELECT light_sleep_until_ts FROM group_sleep_state WHERE group_id = ?1",
                params![group_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(until.map(|u| u > now_ts).unwrap_or(false))
    }

    /// 记录成功发往 QQ 群的主动插话；触发过热浅睡后同时清空窗口计数，防止刚醒冒 1 次泡立刻二次过热浅睡。
    pub fn record_sent_random_chime(
        &self,
        group_id: &str,
        now_ts: i64,
        raw_policy: SleepPolicy,
    ) -> Result<Option<i64>, StoreError> {
        let policy = raw_policy.normalized();
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut row = load_sleep_row_tx(&tx, group_id, now_ts, policy)?;
        row.recent_chime_ts.push(now_ts);
        let cutoff = now_ts.saturating_sub(policy.overheat_window_secs);
        row.recent_chime_ts.retain(|&ts| ts >= cutoff);

        let triggered_sleep = if row.recent_chime_ts.len() >= policy.overheat_chime_threshold {
            let extra = row
                .recent_chime_ts
                .len()
                .saturating_sub(policy.overheat_chime_threshold);
            let span = policy
                .light_sleep_max_secs
                .saturating_sub(policy.light_sleep_min_secs);
            let sleep_secs = match extra {
                0 => policy.light_sleep_min_secs,
                1 => policy.light_sleep_min_secs + span / 2,
                _ => policy.light_sleep_max_secs,
            };
            let target_until = now_ts + sleep_secs;
            if target_until > row.light_sleep_until_ts {
                row.light_sleep_until_ts = target_until;
            }
            row.recent_chime_ts.clear();
            Some(sleep_secs)
        } else if row.stamina < 1.0 {
            // 实发回复耗尽最后一格体力时立即进入浅睡，让 /status 实时准确且避免后续晒图白走多模态门禁
            let sleep_secs = policy.light_sleep_min_secs;
            let target_until = now_ts + sleep_secs;
            if target_until > row.light_sleep_until_ts {
                row.light_sleep_until_ts = target_until;
            }
            Some(sleep_secs)
        } else {
            None
        };

        save_sleep_row_tx(&tx, group_id, &row, now_ts)?;
        tx.commit()?;
        Ok(triggered_sleep)
    }

    pub fn enter_group_deep_sleep(
        &self,
        group_id: &str,
        duration_secs: Option<i64>,
        by_qq: &str,
        now_ts: i64,
        raw_policy: SleepPolicy,
    ) -> Result<GroupSleepSnapshot, StoreError> {
        let policy = raw_policy.normalized();
        let dur = duration_secs
            .map(|d| d.clamp(60, DEEP_SLEEP_INDEFINITE_SECS))
            .unwrap_or(DEEP_SLEEP_INDEFINITE_SECS);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut row = load_sleep_row_tx(&tx, group_id, now_ts, policy)?;
        row.deep_sleep_until_ts = now_ts + dur;
        row.deep_sleep_by = by_qq.trim().to_string();
        save_sleep_row_tx(&tx, group_id, &row, now_ts)?;
        let snap = row.to_snapshot(group_id, now_ts, policy);
        tx.commit()?;
        Ok(snap)
    }

    pub fn wake_group_from_sleep(
        &self,
        group_id: &str,
        now_ts: i64,
        raw_policy: SleepPolicy,
    ) -> Result<GroupSleepSnapshot, StoreError> {
        let policy = raw_policy.normalized();
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut row = load_sleep_row_tx(&tx, group_id, now_ts, policy)?;
        row.deep_sleep_until_ts = 0;
        row.deep_sleep_by.clear();
        row.light_sleep_until_ts = 0;
        row.recent_chime_ts.clear();
        let min_wake_stamina = 3.0_f64.min(policy.stamina_max);
        if row.stamina < min_wake_stamina {
            row.stamina = min_wake_stamina;
        }
        save_sleep_row_tx(&tx, group_id, &row, now_ts)?;
        let snap = row.to_snapshot(group_id, now_ts, policy);
        tx.commit()?;
        Ok(snap)
    }

    pub fn get_group_sleep_snapshot(
        &self,
        group_id: &str,
        now_ts: i64,
        raw_policy: SleepPolicy,
    ) -> Result<GroupSleepSnapshot, StoreError> {
        let policy = raw_policy.normalized();
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let row = load_sleep_row_tx(&tx, group_id, now_ts, policy)?;
        Ok(row.to_snapshot(group_id, now_ts, policy))
    }
}
