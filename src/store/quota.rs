use super::sleep::{try_consume_random_stamina_tx, SleepPolicy, StaminaConsumeOutcome};
use super::{Store, StoreError};
use crate::models::{Scene, TriggerKind, VcpUsage};
use crate::util::lock_unpoisoned;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone)]
pub struct ReserveRequest<'a> {
    pub dedup_key: &'a str,
    pub scene: Scene,
    pub trigger: TriggerKind,
    pub target_id: &'a str,
    pub sender_id: &'a str,
    pub now_ts: i64,
    pub user_cooldown_secs: i64,
    pub group_random_cooldown_secs: i64,
    pub group_random_daily_limit: u64,
    pub sleep_policy: Option<SleepPolicy>,
    pub private_daily_limit: u64,
    pub group_daily_limit: u64,
    pub group_random_soft_stop_calls: u64,
    pub global_daily_limit: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservedQuotaGuard {
    pub reserve_ts: i64,
    pub prev_user_cooldown_ts: Option<i64>,
    pub prev_group_random_cooldown_ts: Option<i64>,
    pub consumed_stamina: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TtsReserveGuard {
    pub session_key: String,
    pub reserve_ts: i64,
    pub char_count: u64,
    pub prev_cooldown_ts: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReserveOutcome {
    Reserved(ReservedQuotaGuard),
    CooldownBlocked(&'static str),
    QuotaBlocked(&'static str),
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ScopeUsageSnapshot {
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_hit_tokens: u64,
    pub cache_miss_tokens: u64,
    pub cache_write_tokens: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MetricsSnapshot {
    pub day_key: String,
    pub global_model_calls: u64,
    pub private_model_calls: u64,
    pub group_model_calls: u64,
    pub actual_qq_replies: u64,
    pub silent_no_replies: u64,
    pub mention_triggers: u64,
    pub followup_triggers: u64,
    pub random_triggers: u64,
    pub model_failures: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_hit_tokens: u64,
    pub cache_miss_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_write_1h_tokens: u64,
    pub relay_input_tokens: u64,
    pub relay_output_tokens: u64,
    pub relay_cache_hit_tokens: u64,
    pub distill_calls: u64,
    pub distill_input_tokens: u64,
    pub distill_output_tokens: u64,
    pub distill_cache_hit_tokens: u64,
    pub tts_replies: u64,
    pub tts_chars: u64,
    pub video_relay_calls: u64,
    pub image_gen_calls: u64,
    pub ledger_total_events: u64,
    pub per_scope: BTreeMap<String, ScopeUsageSnapshot>,
}

impl Store {
    /// 只读查询当日已消耗的群聊主模型调用次数（供读空气阶段提前感知软闸门，零额外开销）。
    pub fn today_group_model_calls(&self, now_ts: i64) -> u64 {
        let day = self.day_key(now_ts);
        let conn = lock_unpoisoned(&self.conn);
        conn.query_row(
            "SELECT value FROM daily_counters WHERE day_key = ?1 AND counter_key = 'group_model_calls'",
            params![day],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .ok()
        .flatten()
        .map(|v| v.max(0) as u64)
        .unwrap_or(0)
    }

    /// 原子检查冷却与日配额并预占额度（所有只读配额校验均先于体力扣减，彻底杜绝撞上限白扣体力）。
    pub fn check_and_reserve_dispatch(
        &self,
        req: ReserveRequest<'_>,
    ) -> Result<ReserveOutcome, StoreError> {
        let day = self.day_key(req.now_ts);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        // 1. 单用户触发冷却
        let user_cd_key = format!("user:{}:{}:{}", req.scene.as_str(), req.target_id, req.sender_id);
        let prev_user_cooldown_ts = get_cooldown_tx(&tx, &user_cd_key)?;
        if req.user_cooldown_secs > 0 {
            if let Some(last_ts) = prev_user_cooldown_ts {
                if req.now_ts - last_ts < req.user_cooldown_secs {
                    mark_blocked_tx(&tx, req.dedup_key, "cooldown_blocked", "user_cooldown", req.now_ts)?;
                    tx.commit()?;
                    return Ok(ReserveOutcome::CooldownBlocked("user_cooldown"));
                }
            }
        }

        // 2. 群随机冷却检查（只读）
        let group_rand_cd_key = format!("group_random:{}", req.target_id);
        let group_rand_daily_key = format!("random_replies:{}", req.target_id);
        let mut prev_group_random_cooldown_ts = None;
        if req.trigger == TriggerKind::GroupRandom {
            prev_group_random_cooldown_ts = get_cooldown_tx(&tx, &group_rand_cd_key)?;
            if req.group_random_cooldown_secs > 0 {
                if let Some(last_ts) = prev_group_random_cooldown_ts {
                    if req.now_ts - last_ts < req.group_random_cooldown_secs {
                        mark_blocked_tx(&tx, req.dedup_key, "cooldown_blocked", "group_random_cooldown", req.now_ts)?;
                        tx.commit()?;
                        return Ok(ReserveOutcome::CooldownBlocked("group_random_cooldown"));
                    }
                }
            }
            if req.sleep_policy.is_none() {
                let cur_rand = get_counter_tx(&tx, &day, &group_rand_daily_key)?;
                if cur_rand >= req.group_random_daily_limit {
                    mark_blocked_tx(&tx, req.dedup_key, "quota_blocked", "group_random_daily_limit", req.now_ts)?;
                    tx.commit()?;
                    return Ok(ReserveOutcome::QuotaBlocked("group_random_daily_limit"));
                }
            }
        }

        // 3. 私聊/群聊分池日限额 & 软闸门（必须在扣除体力之前检查！）
        let (scene_counter_key, scene_limit, scene_reason) = match req.scene {
            Scene::Private => ("private_model_calls", req.private_daily_limit, "private_daily_limit"),
            Scene::Group => ("group_model_calls", req.group_daily_limit, "group_daily_limit"),
        };
        let scene_count = get_counter_tx(&tx, &day, scene_counter_key)?;
        if scene_count >= scene_limit {
            mark_blocked_tx(&tx, req.dedup_key, "quota_blocked", scene_reason, req.now_ts)?;
            tx.commit()?;
            return Ok(ReserveOutcome::QuotaBlocked(scene_reason));
        }
        let effective_soft_stop =
            self.effective_group_random_soft_stop_calls(req.group_random_soft_stop_calls, req.now_ts);
        if req.scene == Scene::Group
            && req.trigger == TriggerKind::GroupRandom
            && effective_soft_stop > 0
            && scene_count >= effective_soft_stop
        {
            mark_blocked_tx(&tx, req.dedup_key, "quota_blocked", "group_random_soft_stop", req.now_ts)?;
            tx.commit()?;
            return Ok(ReserveOutcome::QuotaBlocked("group_random_soft_stop"));
        }

        // 4. 全局总兜底日限额（必须在扣除体力之前检查！）
        if get_counter_tx(&tx, &day, "global_model_calls")? >= req.global_daily_limit {
            mark_blocked_tx(&tx, req.dedup_key, "quota_blocked", "global_daily_limit", req.now_ts)?;
            tx.commit()?;
            return Ok(ReserveOutcome::QuotaBlocked("global_daily_limit"));
        }

        // 5. 动态体力消耗（仅在全部只读上限放行后才执行，绝不白扣体力）
        let mut consumed_stamina = false;
        if req.trigger == TriggerKind::GroupRandom {
            if let Some(policy) = req.sleep_policy {
                match try_consume_random_stamina_tx(&tx, req.target_id, req.now_ts, policy)? {
                    StaminaConsumeOutcome::Consumed { .. } => {
                        consumed_stamina = true;
                    }
                    StaminaConsumeOutcome::DeepSleeping { .. } => {
                        mark_blocked_tx(&tx, req.dedup_key, "filtered", "group_deep_sleep", req.now_ts)?;
                        tx.commit()?;
                        return Ok(ReserveOutcome::QuotaBlocked("group_deep_sleep"));
                    }
                    StaminaConsumeOutcome::LightSleeping { .. } => {
                        mark_blocked_tx(
                            &tx,
                            req.dedup_key,
                            "cooldown_blocked",
                            "group_light_sleep",
                            req.now_ts,
                        )?;
                        tx.commit()?;
                        return Ok(ReserveOutcome::CooldownBlocked("group_light_sleep"));
                    }
                    StaminaConsumeOutcome::DepletedEnteredLightSleep { .. } => {
                        mark_blocked_tx(
                            &tx,
                            req.dedup_key,
                            "cooldown_blocked",
                            "group_stamina_depleted_light_sleep",
                            req.now_ts,
                        )?;
                        tx.commit()?;
                        return Ok(ReserveOutcome::CooldownBlocked(
                            "group_stamina_depleted_light_sleep",
                        ));
                    }
                }
            }
        }

        // 6. 原子预占额度与写入冷却
        inc_counter_tx(&tx, &day, "global_model_calls", 1)?;
        inc_counter_tx(&tx, &day, scene_counter_key, 1)?;
        match req.trigger {
            TriggerKind::GroupMention => inc_counter_tx(&tx, &day, "mention_triggers", 1)?,
            TriggerKind::GroupFollowUp => inc_counter_tx(&tx, &day, "followup_triggers", 1)?,
            TriggerKind::GroupRandom => {
                inc_counter_tx(&tx, &day, "random_triggers", 1)?;
                inc_counter_tx(&tx, &day, &group_rand_daily_key, 1)?;
                set_cooldown_tx(&tx, &group_rand_cd_key, req.now_ts)?;
            }
            TriggerKind::PrivateChat => inc_counter_tx(&tx, &day, "private_triggers", 1)?,
        }
        if req.user_cooldown_secs > 0 {
            set_cooldown_tx(&tx, &user_cd_key, req.now_ts)?;
        }

        tx.execute(
            "UPDATE message_ledger SET state = 'processing', model_called = 1, updated_ts = ?2 WHERE dedup_key = ?1",
            params![req.dedup_key, req.now_ts],
        )?;
        tx.commit()?;
        Ok(ReserveOutcome::Reserved(ReservedQuotaGuard {
            reserve_ts: req.now_ts,
            prev_user_cooldown_ts,
            prev_group_random_cooldown_ts,
            consumed_stamina,
        }))
    }

    /// 退还主模型调用前跳过所预占的额度、冷却与动态体力。
    #[allow(clippy::too_many_arguments)]
    pub fn refund_pre_model_skip(
        &self,
        dedup_key: &str,
        scene: Scene,
        trigger: TriggerKind,
        target_id: &str,
        sender_id: &str,
        reason: &str,
        reserve_ts: i64,
        done_ts: i64,
        guard: &ReservedQuotaGuard,
        sleep_policy: Option<SleepPolicy>,
    ) -> Result<(), StoreError> {
        let day = self.day_key(reserve_ts);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        dec_counter_tx(&tx, &day, "global_model_calls", 1)?;
        let scene_counter_key = match scene {
            Scene::Private => "private_model_calls",
            Scene::Group => "group_model_calls",
        };
        dec_counter_tx(&tx, &day, scene_counter_key, 1)?;

        match trigger {
            TriggerKind::GroupMention => dec_counter_tx(&tx, &day, "mention_triggers", 1)?,
            TriggerKind::GroupFollowUp => dec_counter_tx(&tx, &day, "followup_triggers", 1)?,
            TriggerKind::GroupRandom => {
                dec_counter_tx(&tx, &day, "random_triggers", 1)?;
                let group_rand_daily_key = format!("random_replies:{target_id}");
                dec_counter_tx(&tx, &day, &group_rand_daily_key, 1)?;
                let group_rand_cd_key = format!("group_random:{target_id}");
                restore_cooldown_tx(&tx, &group_rand_cd_key, guard.prev_group_random_cooldown_ts)?;
                if guard.consumed_stamina {
                    if let Some(policy) = sleep_policy {
                        super::sleep::refund_random_stamina_tx(&tx, target_id, done_ts, policy)?;
                    }
                }
            }
            TriggerKind::PrivateChat => dec_counter_tx(&tx, &day, "private_triggers", 1)?,
        }
        let user_cd_key = format!("user:{}:{}:{}", scene.as_str(), target_id, sender_id);
        restore_cooldown_tx(&tx, &user_cd_key, guard.prev_user_cooldown_ts)?;

        tx.execute(
            "UPDATE message_ledger SET state = 'no_reply', model_called = 0, filter_reason = ?2, updated_ts = ?3 WHERE dedup_key = ?1",
            params![dedup_key, reason, done_ts],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_cooldown_ts(&self, cooldown_key: &str) -> Result<Option<i64>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let val = conn
            .query_row(
                "SELECT last_ts FROM cooldowns WHERE cooldown_key = ?1",
                params![cooldown_key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(val)
    }

    pub fn record_distill_usage(&self, usage: &VcpUsage, now_ts: i64) -> Result<(), StoreError> {
        let day = self.day_key(now_ts);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        inc_counter_tx(&tx, &day, "distill_calls", 1)?;
        inc_counter_tx(&tx, &day, "distill_input_tokens", usage.input_tokens)?;
        inc_counter_tx(&tx, &day, "distill_output_tokens", usage.output_tokens)?;
        inc_counter_tx(&tx, &day, "distill_cache_hit_tokens", usage.cache_hit_tokens)?;
        tx.commit()?;
        Ok(())
    }

    /// 原子检查并预占每日 TTS 语音条配额与自发语音冷却，返回用于精准回滚冷却的 Guard。
    pub fn try_reserve_tts_slot(
        &self,
        session_key: &str,
        explicit_request: bool,
        daily_limit: u64,
        cooldown_secs: i64,
        char_count: u64,
        now_ts: i64,
    ) -> Result<Option<TtsReserveGuard>, StoreError> {
        if daily_limit == 0 {
            return Ok(None);
        }
        let day = self.day_key(now_ts);
        let cd_key = format!("tts:{session_key}");
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let used_today = get_counter_tx(&tx, &day, "tts_replies")?;
        if used_today >= daily_limit {
            tx.commit()?;
            return Ok(None);
        }
        let prev_cooldown_ts = get_cooldown_tx(&tx, &cd_key)?;
        if !explicit_request && cooldown_secs > 0 {
            if let Some(last_ts) = prev_cooldown_ts {
                if now_ts - last_ts < cooldown_secs {
                    tx.commit()?;
                    return Ok(None);
                }
            }
        }
        inc_counter_tx(&tx, &day, "tts_replies", 1)?;
        inc_counter_tx(&tx, &day, "tts_chars", char_count)?;
        set_cooldown_tx(&tx, &cd_key, now_ts)?;
        tx.commit()?;
        Ok(Some(TtsReserveGuard {
            session_key: session_key.to_string(),
            reserve_ts: now_ts,
            char_count,
            prev_cooldown_ts,
        }))
    }

    /// TTS 合成或语音发送失败时，退还配额并精准还原旧冷却时间戳（不因瞬断锁死自发语音）。
    pub fn refund_tts_slot(&self, guard: &TtsReserveGuard) -> Result<(), StoreError> {
        let day = self.day_key(guard.reserve_ts);
        let cd_key = format!("tts:{}", guard.session_key);
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        dec_counter_tx(&tx, &day, "tts_replies", 1)?;
        dec_counter_tx(&tx, &day, "tts_chars", guard.char_count)?;
        restore_cooldown_tx(&tx, &cd_key, guard.prev_cooldown_ts)?;
        tx.commit()?;
        Ok(())
    }

    pub fn metrics_snapshot(&self, now_ts: i64) -> Result<MetricsSnapshot, StoreError> {
        let day = self.day_key(now_ts);
        let conn = lock_unpoisoned(&self.conn);

        let mut stmt =
            conn.prepare("SELECT counter_key, value FROM daily_counters WHERE day_key = ?1")?;
        let rows = stmt.query_map(params![&day], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        let mut map = HashMap::new();
        let mut per_scope: BTreeMap<String, ScopeUsageSnapshot> = BTreeMap::new();
        for row in rows {
            let (k, v) = row?;
            let val = v.max(0) as u64;
            if let Some(scope) = k.strip_prefix("scope_calls:") {
                per_scope.entry(scope.to_string()).or_default().calls = val;
            } else if let Some(scope) = k.strip_prefix("scope_in:") {
                per_scope.entry(scope.to_string()).or_default().input_tokens = val;
            } else if let Some(scope) = k.strip_prefix("scope_out:") {
                per_scope.entry(scope.to_string()).or_default().output_tokens = val;
            } else if let Some(scope) = k.strip_prefix("scope_hit:") {
                per_scope.entry(scope.to_string()).or_default().cache_hit_tokens = val;
            } else if let Some(scope) = k.strip_prefix("scope_miss:") {
                per_scope.entry(scope.to_string()).or_default().cache_miss_tokens = val;
            } else if let Some(scope) = k.strip_prefix("scope_write:") {
                per_scope.entry(scope.to_string()).or_default().cache_write_tokens = val;
            } else {
                map.insert(k, val);
            }
        }

        let ledger_total: i64 =
            conn.query_row("SELECT COUNT(*) FROM message_ledger", [], |r| r.get(0))?;

        Ok(MetricsSnapshot {
            day_key: day,
            global_model_calls: *map.get("global_model_calls").unwrap_or(&0),
            private_model_calls: *map.get("private_model_calls").unwrap_or(&0),
            group_model_calls: *map.get("group_model_calls").unwrap_or(&0),
            actual_qq_replies: *map.get("actual_qq_replies").unwrap_or(&0),
            silent_no_replies: *map.get("silent_no_replies").unwrap_or(&0),
            mention_triggers: *map.get("mention_triggers").unwrap_or(&0),
            followup_triggers: *map.get("followup_triggers").unwrap_or(&0),
            random_triggers: *map.get("random_triggers").unwrap_or(&0),
            model_failures: *map.get("model_failures").unwrap_or(&0),
            input_tokens: *map.get("input_tokens").unwrap_or(&0),
            output_tokens: *map.get("output_tokens").unwrap_or(&0),
            cache_hit_tokens: *map.get("cache_hit_tokens").unwrap_or(&0),
            cache_miss_tokens: *map.get("cache_miss_tokens").unwrap_or(&0),
            cache_write_tokens: *map.get("cache_write_tokens").unwrap_or(&0),
            cache_write_1h_tokens: *map.get("cache_write_1h_tokens").unwrap_or(&0),
            relay_input_tokens: *map.get("relay_input_tokens").unwrap_or(&0),
            relay_output_tokens: *map.get("relay_output_tokens").unwrap_or(&0),
            relay_cache_hit_tokens: *map.get("relay_cache_hit_tokens").unwrap_or(&0),
            distill_calls: *map.get("distill_calls").unwrap_or(&0),
            distill_input_tokens: *map.get("distill_input_tokens").unwrap_or(&0),
            distill_output_tokens: *map.get("distill_output_tokens").unwrap_or(&0),
            distill_cache_hit_tokens: *map.get("distill_cache_hit_tokens").unwrap_or(&0),
            tts_replies: *map.get("tts_replies").unwrap_or(&0),
            tts_chars: *map.get("tts_chars").unwrap_or(&0),
            video_relay_calls: *map.get("video_relay_calls").unwrap_or(&0),
            image_gen_calls: *map.get("image_gen_calls").unwrap_or(&0),
            ledger_total_events: ledger_total.max(0) as u64,
            per_scope,
        })
    }
}

fn mark_blocked_tx(
    tx: &rusqlite::Transaction<'_>,
    dedup_key: &str,
    state: &str,
    reason: &str,
    now_ts: i64,
) -> Result<(), rusqlite::Error> {
    tx.execute(
        "UPDATE message_ledger SET state = ?2, filter_reason = ?3, updated_ts = ?4 WHERE dedup_key = ?1",
        params![dedup_key, state, reason, now_ts],
    )?;
    Ok(())
}

pub(super) fn record_usage_tx(
    tx: &rusqlite::Transaction<'_>,
    day: &str,
    usage: &VcpUsage,
    scope: Option<&str>,
) -> Result<(), rusqlite::Error> {
    inc_counter_tx(tx, day, "input_tokens", usage.input_tokens)?;
    inc_counter_tx(tx, day, "output_tokens", usage.output_tokens)?;
    inc_counter_tx(tx, day, "cache_hit_tokens", usage.cache_hit_tokens)?;
    inc_counter_tx(tx, day, "cache_miss_tokens", usage.cache_miss_tokens)?;
    if usage.cache_write_tokens > 0 {
        inc_counter_tx(tx, day, "cache_write_tokens", usage.cache_write_tokens)?;
    }
    if usage.cache_write_1h_tokens > 0 {
        inc_counter_tx(tx, day, "cache_write_1h_tokens", usage.cache_write_1h_tokens)?;
    }
    inc_counter_tx(tx, day, "relay_input_tokens", usage.relay_input_tokens)?;
    inc_counter_tx(tx, day, "relay_output_tokens", usage.relay_output_tokens)?;
    inc_counter_tx(tx, day, "relay_cache_hit_tokens", usage.relay_cache_hit_tokens)?;

    if let Some(sc) = scope.filter(|s| !s.is_empty()) {
        inc_counter_tx(tx, day, &format!("scope_calls:{sc}"), 1)?;
        inc_counter_tx(tx, day, &format!("scope_in:{sc}"), usage.input_tokens)?;
        inc_counter_tx(tx, day, &format!("scope_out:{sc}"), usage.output_tokens)?;
        inc_counter_tx(tx, day, &format!("scope_hit:{sc}"), usage.cache_hit_tokens)?;
        inc_counter_tx(tx, day, &format!("scope_miss:{sc}"), usage.cache_miss_tokens)?;
        if usage.cache_write_tokens > 0 {
            inc_counter_tx(tx, day, &format!("scope_write:{sc}"), usage.cache_write_tokens)?;
        }
    }
    Ok(())
}

fn get_counter_tx(
    tx: &rusqlite::Transaction<'_>,
    day: &str,
    key: &str,
) -> Result<u64, rusqlite::Error> {
    let val: Option<i64> = tx
        .query_row(
            "SELECT value FROM daily_counters WHERE day_key = ?1 AND counter_key = ?2",
            params![day, key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(val.unwrap_or(0).max(0) as u64)
}

pub(super) fn inc_counter_tx(
    tx: &rusqlite::Transaction<'_>,
    day: &str,
    key: &str,
    delta: u64,
) -> Result<(), rusqlite::Error> {
    if delta == 0 {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO daily_counters (day_key, counter_key, value) VALUES (?1, ?2, ?3)
         ON CONFLICT(day_key, counter_key) DO UPDATE SET value = value + excluded.value",
        params![day, key, delta as i64],
    )?;
    Ok(())
}

pub(super) fn dec_counter_tx(
    tx: &rusqlite::Transaction<'_>,
    day: &str,
    key: &str,
    delta: u64,
) -> Result<(), rusqlite::Error> {
    if delta == 0 {
        return Ok(());
    }
    tx.execute(
        "UPDATE daily_counters SET value = MAX(0, value - ?3) WHERE day_key = ?1 AND counter_key = ?2",
        params![day, key, delta as i64],
    )?;
    Ok(())
}

fn get_cooldown_tx(
    tx: &rusqlite::Transaction<'_>,
    key: &str,
) -> Result<Option<i64>, rusqlite::Error> {
    tx.query_row(
        "SELECT last_ts FROM cooldowns WHERE cooldown_key = ?1",
        params![key],
        |r| r.get(0),
    )
    .optional()
}

fn set_cooldown_tx(
    tx: &rusqlite::Transaction<'_>,
    key: &str,
    now_ts: i64,
) -> Result<(), rusqlite::Error> {
    tx.execute(
        "INSERT INTO cooldowns (cooldown_key, last_ts) VALUES (?1, ?2)
         ON CONFLICT(cooldown_key) DO UPDATE SET last_ts = excluded.last_ts",
        params![key, now_ts],
    )?;
    Ok(())
}

pub(super) fn restore_cooldown_tx(
    tx: &rusqlite::Transaction<'_>,
    key: &str,
    prev_ts: Option<i64>,
) -> Result<(), rusqlite::Error> {
    match prev_ts {
        Some(ts) => set_cooldown_tx(tx, key, ts),
        None => {
            tx.execute("DELETE FROM cooldowns WHERE cooldown_key = ?1", params![key])?;
            Ok(())
        }
    }
}
