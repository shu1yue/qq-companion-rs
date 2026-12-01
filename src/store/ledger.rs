use super::quota::{dec_counter_tx, inc_counter_tx, record_usage_tx, restore_cooldown_tx};
use super::{ReservedQuotaGuard, Store, StoreError};
use crate::models::{Scene, TriggerKind, VcpUsage};
use crate::util::lock_unpoisoned;
use rand::Rng;
use rusqlite::{params, OptionalExtension, TransactionBehavior};

#[derive(Debug, Clone)]
pub struct ExistingLedgerRecord {
    pub dedup_key: String,
    pub state: String,
    pub sampled: bool,
    pub sample_roll: Option<f64>,
    pub sample_hit: bool,
    pub model_called: bool,
    pub qq_replied: bool,
    pub cached_reply_json: Option<String>,
    pub created_ts: i64,
}

#[derive(Debug, Clone)]
pub enum EventRegistration {
    New,
    Duplicate(ExistingLedgerRecord),
}

impl Store {
    /// 幂等登记事件：若相同 dedup_key 或相同 raw_event_hash 已出现过，直接返回历史状态，绝不重跑或重抽样
    #[allow(clippy::too_many_arguments)]
    pub fn register_or_get_event(
        &self,
        dedup_key: &str,
        platform_message_id: &str,
        raw_event_hash: &str,
        scene: Scene,
        target_id: &str,
        sender_id: &str,
        now_ts: i64,
    ) -> Result<EventRegistration, StoreError> {
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let existing = tx
            .query_row(
                "SELECT dedup_key, state, sampled, sample_roll, sample_hit, model_called, qq_replied, cached_reply_json, first_seen_ts
                 FROM message_ledger
                 WHERE dedup_key = ?1 OR raw_event_hash = ?2
                 LIMIT 1",
                params![dedup_key, raw_event_hash],
                |row| {
                    Ok(ExistingLedgerRecord {
                        dedup_key: row.get(0)?,
                        state: row.get(1)?,
                        sampled: row.get::<_, i64>(2)? != 0,
                        sample_roll: row.get(3)?,
                        sample_hit: row.get::<_, i64>(4)? != 0,
                        model_called: row.get::<_, i64>(5)? != 0,
                        qq_replied: row.get::<_, i64>(6)? != 0,
                        cached_reply_json: row.get(7)?,
                        created_ts: row.get(8)?,
                    })
                },
            )
            .optional()?;

        if let Some(rec) = existing {
            return Ok(EventRegistration::Duplicate(rec));
        }

        tx.execute(
            "INSERT INTO message_ledger (
                dedup_key, platform_message_id, raw_event_hash, scene, target_id, sender_id,
                first_seen_ts, state, updated_ts
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'received', ?7)",
            params![
                dedup_key,
                platform_message_id,
                raw_event_hash,
                scene.as_str(),
                target_id,
                sender_id,
                now_ts
            ],
        )?;
        tx.commit()?;
        Ok(EventRegistration::New)
    }

    pub fn update_state(
        &self,
        dedup_key: &str,
        state: &str,
        reason: Option<&str>,
        now_ts: i64,
    ) -> Result<(), StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        conn.execute(
            "UPDATE message_ledger SET state = ?2, filter_reason = COALESCE(?3, filter_reason), updated_ts = ?4 WHERE dedup_key = ?1",
            params![dedup_key, state, reason, now_ts],
        )?;
        Ok(())
    }

    /// 本地抽样并持久化抽样结果：同一消息重试永远返回首次抽样结果
    pub fn get_or_draw_sample(
        &self,
        dedup_key: &str,
        rate: f64,
        roll_override: Option<f64>,
        now_ts: i64,
    ) -> Result<(f64, bool), StoreError> {
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let current: Option<(i64, Option<f64>, i64)> = tx
            .query_row(
                "SELECT sampled, sample_roll, sample_hit FROM message_ledger WHERE dedup_key = ?1",
                params![dedup_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;

        if let Some((1, Some(saved_roll), saved_hit)) = current {
            return Ok((saved_roll, saved_hit != 0));
        }

        let roll = match roll_override {
            Some(v) => v.clamp(0.0, 0.999_999_999),
            None => rand::thread_rng().gen::<f64>(),
        };
        let hit = rate > 0.0 && roll < rate;
        let state = if hit { "sampled_hit" } else { "sampled_skip" };

        tx.execute(
            "UPDATE message_ledger
             SET sampled = 1, sample_roll = ?2, sample_hit = ?3, state = ?4, updated_ts = ?5
             WHERE dedup_key = ?1",
            params![dedup_key, roll, i64::from(hit), state, now_ts],
        )?;

        let day = self.day_key(now_ts);
        inc_counter_tx(&tx, &day, "sampled_messages", 1)?;
        tx.commit()?;
        Ok((roll, hit))
    }

    /// 记录模型返回的 Token 用量（含分群账单），按 `day_ts` 归属日期防止跨午夜分裂，并缓存待发分段。
    #[allow(clippy::too_many_arguments)]
    pub fn record_model_segments_for_scope_on_day(
        &self,
        dedup_key: &str,
        scope: Option<&str>,
        segments: &[String],
        usage: &VcpUsage,
        store_cached_reply: bool,
        day_ts: i64,
        done_ts: i64,
    ) -> Result<(), StoreError> {
        let day = self.day_key(day_ts);
        let cached = if store_cached_reply {
            serde_json::to_string(segments).ok()
        } else {
            None
        };

        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        record_usage_tx(&tx, &day, usage, scope)?;
        tx.execute(
            "UPDATE message_ledger SET cached_reply_json = ?2, updated_ts = ?3 WHERE dedup_key = ?1",
            params![dedup_key, cached, done_ts],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn record_model_segments_for_scope(
        &self,
        dedup_key: &str,
        scope: Option<&str>,
        segments: &[String],
        usage: &VcpUsage,
        store_cached_reply: bool,
        now_ts: i64,
    ) -> Result<(), StoreError> {
        self.record_model_segments_for_scope_on_day(
            dedup_key,
            scope,
            segments,
            usage,
            store_cached_reply,
            now_ts,
            now_ts,
        )
    }

    pub fn record_model_segments(
        &self,
        dedup_key: &str,
        segments: &[String],
        usage: &VcpUsage,
        store_cached_reply: bool,
        now_ts: i64,
    ) -> Result<(), StoreError> {
        self.record_model_segments_for_scope(
            dedup_key,
            None,
            segments,
            usage,
            store_cached_reply,
            now_ts,
        )
    }

    /// 更新尚未发完的剩余待发分段缓存（第 2 段发送失败时仅保留未发段落，防重发时重复发第 1 段）
    pub fn update_cached_reply_segments(
        &self,
        dedup_key: &str,
        remaining_segments: &[String],
        now_ts: i64,
    ) -> Result<(), StoreError> {
        let cached = if remaining_segments.is_empty() {
            None
        } else {
            serde_json::to_string(remaining_segments).ok()
        };
        let conn = lock_unpoisoned(&self.conn);
        conn.execute(
            "UPDATE message_ledger SET cached_reply_json = ?2, updated_ts = ?3 WHERE dedup_key = ?1",
            params![dedup_key, cached, now_ts],
        )?;
        Ok(())
    }

    pub fn mark_replied_on_day(
        &self,
        dedup_key: &str,
        sent_messages: u64,
        day_ts: i64,
        done_ts: i64,
    ) -> Result<(), StoreError> {
        let day = self.day_key(day_ts);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        inc_counter_tx(&tx, &day, "actual_qq_replies", sent_messages)?;
        tx.execute(
            "UPDATE message_ledger SET state = 'replied', qq_replied = 1, cached_reply_json = NULL, updated_ts = ?2 WHERE dedup_key = ?1",
            params![dedup_key, done_ts],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn mark_replied(
        &self,
        dedup_key: &str,
        sent_messages: u64,
        now_ts: i64,
    ) -> Result<(), StoreError> {
        self.mark_replied_on_day(dedup_key, sent_messages, now_ts, now_ts)
    }

    /// 模型返回 `<NO_REPLY>` / 捂嘴 / 保鲜锁丢弃静默：
    /// - 严格按预占时的 `reserve_ts` 归属日期（杜绝跨午夜减错日期）；
    /// - 如实记录已消耗 Token（含分群账单）；
    /// - 还原 `user_cooldown` 为旧时间戳，绝不因未发出回复而误锁群友后续 `@`！
    #[allow(clippy::too_many_arguments)]
    pub fn mark_no_reply_with_guard(
        &self,
        dedup_key: &str,
        scene: Scene,
        trigger: TriggerKind,
        target_id: &str,
        sender_id: &str,
        scope: Option<&str>,
        usage: &VcpUsage,
        reason: &str,
        done_ts: i64,
        guard: Option<&ReservedQuotaGuard>,
    ) -> Result<(), StoreError> {
        let reserve_ts = guard.map(|g| g.reserve_ts).unwrap_or(done_ts);
        let day = self.day_key(reserve_ts);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        record_usage_tx(&tx, &day, usage, scope)?;
        inc_counter_tx(&tx, &day, "silent_no_replies", 1)?;

        if trigger == TriggerKind::GroupRandom {
            let group_rand_daily_key = format!("random_replies:{target_id}");
            dec_counter_tx(&tx, &day, &group_rand_daily_key, 1)?;
        }
        if let Some(g) = guard {
            let user_cd_key = format!("user:{}:{}:{}", scene.as_str(), target_id, sender_id);
            restore_cooldown_tx(&tx, &user_cd_key, g.prev_user_cooldown_ts)?;
            if trigger == TriggerKind::GroupRandom {
                let rand_cd_key = format!("group_random:{target_id}");
                restore_cooldown_tx(&tx, &rand_cd_key, g.prev_group_random_cooldown_ts)?;
            }
        }

        tx.execute(
            "UPDATE message_ledger SET state = 'no_reply', filter_reason = ?2, cached_reply_json = NULL, updated_ts = ?3 WHERE dedup_key = ?1",
            params![dedup_key, reason, done_ts],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// WS 首段发送即失败（0 段发出）时：保留 `ws_send_failed` 状态与待补发缓存，
    /// 但退还本次预占的群随机日次数与用户/群随机冷却，避免发不出去却白扣额度与锁死冷却。
    pub fn refund_ws_zero_sent_quota(
        &self,
        scene: Scene,
        trigger: TriggerKind,
        target_id: &str,
        sender_id: &str,
        guard: &ReservedQuotaGuard,
    ) -> Result<(), StoreError> {
        let day = self.day_key(guard.reserve_ts);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if trigger == TriggerKind::GroupRandom {
            let group_rand_daily_key = format!("random_replies:{target_id}");
            dec_counter_tx(&tx, &day, &group_rand_daily_key, 1)?;
            let rand_cd_key = format!("group_random:{target_id}");
            restore_cooldown_tx(&tx, &rand_cd_key, guard.prev_group_random_cooldown_ts)?;
        }
        let user_cd_key = format!("user:{}:{}:{}", scene.as_str(), target_id, sender_id);
        restore_cooldown_tx(&tx, &user_cd_key, guard.prev_user_cooldown_ts)?;
        tx.commit()?;
        Ok(())
    }

    /// 仅记录轻量初筛/中转层（如配额预占前的视觉 Flash 晒图初筛）的 Token 用量，
    /// 不递增 `global_model_calls` / `group_model_calls` / `scope_calls`。
    pub fn record_relay_usage(&self, usage: &VcpUsage, now_ts: i64) -> Result<(), StoreError> {
        if usage.is_empty() {
            return Ok(());
        }
        let day = self.day_key(now_ts);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        record_usage_tx(&tx, &day, usage, None)?;
        tx.commit()?;
        Ok(())
    }

    /// 模型调用失败/90s 超时时：
    /// - 持久化记入所有已消费的 partial FC / Omni relay Token 与分群调用计数（消除隐形账单）；
    /// - 还原用户冷却、群随机冷却与未发出的随机日计数，方便群友重试 `@`。
    #[allow(clippy::too_many_arguments)]
    pub fn mark_failed_with_usage(
        &self,
        dedup_key: &str,
        scene: Scene,
        trigger: TriggerKind,
        target_id: &str,
        sender_id: &str,
        scope: Option<&str>,
        usage: &VcpUsage,
        error_code: &str,
        done_ts: i64,
        guard: Option<&ReservedQuotaGuard>,
    ) -> Result<(), StoreError> {
        let reserve_ts = guard.map(|g| g.reserve_ts).unwrap_or(done_ts);
        let day = self.day_key(reserve_ts);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        record_usage_tx(&tx, &day, usage, scope)?;
        inc_counter_tx(&tx, &day, "model_failures", 1)?;
        if trigger == TriggerKind::GroupRandom {
            let group_rand_daily_key = format!("random_replies:{target_id}");
            dec_counter_tx(&tx, &day, &group_rand_daily_key, 1)?;
        }
        if let Some(g) = guard {
            let user_cd_key = format!("user:{}:{}:{}", scene.as_str(), target_id, sender_id);
            restore_cooldown_tx(&tx, &user_cd_key, g.prev_user_cooldown_ts)?;
            if trigger == TriggerKind::GroupRandom {
                let rand_cd_key = format!("group_random:{target_id}");
                restore_cooldown_tx(&tx, &rand_cd_key, g.prev_group_random_cooldown_ts)?;
            }
        }
        tx.execute(
            "UPDATE message_ledger SET state = 'failed', error_code = ?2, updated_ts = ?3 WHERE dedup_key = ?1",
            params![dedup_key, error_code, done_ts],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 非模型调用阶段的失败（语音转写、拉图、WS 发送失败）：仅落账本错误码，绝不污染 `model_failures` 统计。
    pub fn mark_pre_model_failed(
        &self,
        dedup_key: &str,
        error_code: &str,
        now_ts: i64,
    ) -> Result<(), StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        conn.execute(
            "UPDATE message_ledger SET state = 'failed', error_code = ?2, updated_ts = ?3 WHERE dedup_key = ?1",
            params![dedup_key, error_code, now_ts],
        )?;
        Ok(())
    }

    pub fn mark_failed(
        &self,
        dedup_key: &str,
        error_code: &str,
        now_ts: i64,
    ) -> Result<(), StoreError> {
        let day = self.day_key(now_ts);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        inc_counter_tx(&tx, &day, "model_failures", 1)?;
        tx.execute(
            "UPDATE message_ledger SET state = 'failed', error_code = ?2, updated_ts = ?3 WHERE dedup_key = ?1",
            params![dedup_key, error_code, now_ts],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_ledger_record(
        &self,
        dedup_key: &str,
    ) -> Result<Option<ExistingLedgerRecord>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let rec = conn
            .query_row(
                "SELECT dedup_key, state, sampled, sample_roll, sample_hit, model_called, qq_replied, cached_reply_json, first_seen_ts
                 FROM message_ledger
                 WHERE dedup_key = ?1
                 LIMIT 1",
                params![dedup_key],
                |row| {
                    Ok(ExistingLedgerRecord {
                        dedup_key: row.get(0)?,
                        state: row.get(1)?,
                        sampled: row.get::<_, i64>(2)? != 0,
                        sample_roll: row.get(3)?,
                        sample_hit: row.get::<_, i64>(4)? != 0,
                        model_called: row.get::<_, i64>(5)? != 0,
                        qq_replied: row.get::<_, i64>(6)? != 0,
                        cached_reply_json: row.get(7)?,
                        created_ts: row.get(8)?,
                    })
                },
            )
            .optional()?;
        Ok(rec)
    }

    pub fn get_ledger_state(
        &self,
        dedup_key: &str,
    ) -> Result<Option<(String, Option<String>)>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let row = conn
            .query_row(
                "SELECT state, filter_reason FROM message_ledger WHERE dedup_key = ?1",
                params![dedup_key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        Ok(row)
    }
}
