use super::sleep_cmd::{format_duration_cn, parse_owner_sleep_command, OwnerSleepCommand};
use super::BridgeService;
use crate::config::CacheMode;
use crate::models::{NormalizedMessage, Scene};
use crate::store::{
    GroupSleepSnapshot, MetricsSnapshot, SleepPolicy, DEEP_SLEEP_INDEFINITE_THRESHOLD_SECS,
};
use tracing::{info, warn};

fn format_snapshot_line(snap: &GroupSleepSnapshot, show_gid: bool) -> String {
    let prefix = if show_gid {
        format!("群{}：", snap.group_id)
    } else {
        String::new()
    };
    let state_desc = if snap.deep_sleep_remaining_secs > 0 {
        if snap.deep_sleep_remaining_secs >= DEEP_SLEEP_INDEFINITE_THRESHOLD_SECS {
            "深睡暂停中（直到你喊我醒来）".to_string()
        } else {
            format!(
                "深睡暂停中（剩余约{}）",
                format_duration_cn(snap.deep_sleep_remaining_secs)
            )
        }
    } else if snap.light_sleep_remaining_secs > 0 {
        format!(
            "浅睡回蓝中（剩余约{}，@必醒）",
            format_duration_cn(snap.light_sleep_remaining_secs)
        )
    } else {
        "清醒在线".to_string()
    };
    format!(
        "{prefix}{state_desc} | 体力 {:.1}/{:.0} 格（近30分钟主动冒泡 {} 次）",
        snap.stamina, snap.stamina_max, snap.recent_chimes_in_window
    )
}

/// 估算今日百炼账单（RMB 元，按百炼北京节点官方实价口径）：
/// - 主对话 qwen4-max：未命中输入 ¥10/M、缓存命中（隐式/显式）¥0.5/M、5m 显式写入 ¥12.5/M、1h 显式写入 ¥20/M、输出（含思考链）¥30/M；
/// - 视频 Omni 按 qwen3.8-omni-flash 口径；后台记忆提炼/胶囊折叠按 qwen3.7-flash 口径。
pub(super) fn estimate_daily_cost_cny(snap: &MetricsSnapshot, _cache_mode: CacheMode) -> f64 {
    let main_in = snap.input_tokens.saturating_sub(snap.relay_input_tokens);
    let main_out = snap.output_tokens.saturating_sub(snap.relay_output_tokens);
    let main_hit = snap
        .cache_hit_tokens
        .saturating_sub(snap.relay_cache_hit_tokens);
    let main_write_total = snap.cache_write_tokens;
    let main_write_1h = snap.cache_write_1h_tokens.min(main_write_total);
    let main_write_5m = main_write_total.saturating_sub(main_write_1h);
    let main_miss = main_in
        .saturating_sub(main_hit)
        .saturating_sub(main_write_total);

    let main_cost = (main_miss as f64) * 10.0e-6
        + (main_hit as f64) * 0.5e-6
        + (main_write_5m as f64) * 12.5e-6
        + (main_write_1h as f64) * 20.0e-6
        + (main_out as f64) * 30.0e-6;

    let relay_miss = snap
        .relay_input_tokens
        .saturating_sub(snap.relay_cache_hit_tokens);
    let relay_cost = (relay_miss as f64) * 1.8e-6
        + (snap.relay_cache_hit_tokens as f64) * 0.36e-6
        + (snap.relay_output_tokens as f64) * 7.2e-6;

    let distill_miss = snap
        .distill_input_tokens
        .saturating_sub(snap.distill_cache_hit_tokens);
    let distill_cost = (distill_miss as f64) * 0.3e-6
        + (snap.distill_cache_hit_tokens as f64) * 0.06e-6
        + (snap.distill_output_tokens as f64) * 1.2e-6;
    let image_gen_cost = (snap.image_gen_calls as f64) * 0.08;

    main_cost + relay_cost + distill_cost + image_gen_cost
}

impl BridgeService {
    pub(super) fn sleep_policy(&self) -> SleepPolicy {
        SleepPolicy {
            stamina_max: self.cfg.stamina_max as f64,
            stamina_refill_secs: self.cfg.stamina_refill_secs,
            overheat_window_secs: self.cfg.overheat_window_secs,
            overheat_chime_threshold: self.cfg.overheat_chime_threshold,
            light_sleep_min_secs: self.cfg.light_sleep_min_secs,
            light_sleep_max_secs: self.cfg.light_sleep_max_secs,
        }
        .normalized()
    }

    pub(super) async fn try_handle_owner_sleep_command(
        &self,
        msg: &NormalizedMessage,
        is_reply_to_bot: bool,
        now_ts: i64,
    ) -> bool {
        if self.cfg.owner_qq.is_empty() || msg.sender_id != self.cfg.owner_qq {
            return false;
        }
        // 主人在群里显式 @ 其他人/同行 Bot（如 `@BotB /sleep`）且未 @ 自己时，绝不抢单误睡自己
        if msg.scene == Scene::Group && !msg.mention_bot && !msg.mentioned_qqs.is_empty() {
            return false;
        }
        let is_sleeping_group = msg
            .group_id
            .as_deref()
            .and_then(|gid| self.store.is_group_deep_sleeping(gid, now_ts).ok())
            .unwrap_or(false);
        let addressed =
            msg.mention_bot || is_reply_to_bot || msg.name_matched || is_sleeping_group;
        let Some(cmd) =
            parse_owner_sleep_command(&msg.text, msg.scene, addressed, &self.cfg.bot_aliases)
        else {
            return false;
        };
        // 私聊自然口语（如“起床了/开工啦/回来啦”）仅在确实有群处于深睡时才按唤醒处理，避免日常闲聊被劫持
        let trimmed = msg.text.trim();
        let is_slash = trimmed.starts_with('/') || trimmed.starts_with('／');
        if msg.scene == Scene::Private
            && !is_slash
            && matches!(cmd, OwnerSleepCommand::Wake { target_group_id: None })
        {
            let any_sleeping = self.cfg.allowed_group_ids.iter().any(|gid| {
                self.store
                    .is_group_deep_sleeping(gid, now_ts)
                    .unwrap_or(false)
            });
            if !any_sleeping {
                return false;
            }
        }

        let skip_ctx_record = matches!(
            cmd,
            OwnerSleepCommand::Status { .. }
                | OwnerSleepCommand::Stats { .. }
                | OwnerSleepCommand::Graph { .. }
                | OwnerSleepCommand::DeepDistill { .. }
        );
        let reply_text = self.execute_owner_command(cmd, msg, now_ts);
        let _ = self
            .store
            .update_state(&msg.dedup_key, "replied", Some("owner_sleep_command"), now_ts);
        match self
            .ws_hub
            .send_text_message(msg.scene, msg.target_id(), &reply_text, self.ws_ack_timeout)
            .await
        {
            Ok(maybe_mid) => {
                if !skip_ctx_record {
                    if let Some(gid) = msg.group_id.as_deref() {
                        let bot_mid = maybe_mid
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| format!("bot-cmd-{now_ts}"));
                        self.record_bot_outbound(gid, &bot_mid, &reply_text, now_ts);
                    }
                }
            }
            Err(err) => {
                warn!(error = %err, "发送主人控制口令回执失败");
            }
        }
        true
    }

    fn resolve_target_groups(
        &self,
        explicit_gid: Option<&str>,
        current_gid: Option<&str>,
    ) -> Result<Vec<String>, String> {
        if let Some(g) = explicit_gid {
            if !self.cfg.allowed_group_ids.is_empty() && !self.cfg.allowed_group_ids.contains(g) {
                return Err(format!("群号 {g} 不在当前白名单中，已忽略操作。"));
            }
            return Ok(vec![g.to_string()]);
        }
        if let Some(gid) = current_gid {
            return Ok(vec![gid.to_string()]);
        }
        let mut all: Vec<String> = self.cfg.allowed_group_ids.iter().cloned().collect();
        all.sort();
        Ok(all)
    }

    fn execute_owner_command(
        &self,
        cmd: OwnerSleepCommand,
        msg: &NormalizedMessage,
        now_ts: i64,
    ) -> String {
        let policy = self.sleep_policy();
        match cmd {
            OwnerSleepCommand::InvalidSleepDuration { raw } => format!(
                "没看懂时长「{raw}」，支持格式：/sleep [群号] 30m、1.5h、2h、1个半小时、forever（永久）。"
            ),
            OwnerSleepCommand::InvalidCommandArg { cmd, raw } => format!(
                "没看懂 {cmd} 的参数「{raw}」，群号请填纯数字（例如 {cmd} 123456789），不填则作用于当前群/全部群。"
            ),
            OwnerSleepCommand::DeepSleep {
                target_group_id,
                duration_secs,
            } => {
                let groups = match self
                    .resolve_target_groups(target_group_id.as_deref(), msg.group_id.as_deref())
                {
                    Ok(g) if !g.is_empty() => g,
                    Ok(_) => return "当前没有可操作的白名单群。".to_string(),
                    Err(e) => return e,
                };
                for gid in &groups {
                    if let Err(err) = self.store.enter_group_deep_sleep(
                        gid,
                        duration_secs,
                        &msg.sender_id,
                        now_ts,
                        policy,
                    ) {
                        warn!(group_id = %gid, error = %err, "写入深睡状态失败");
                    }
                    self.buffer.record_followup_silent(gid);
                }
                info!(groups = ?groups, duration_secs = ?duration_secs, "主人指令触发深睡暂停");
                let scope_label = match (groups.as_slice(), msg.group_id.as_deref()) {
                    ([single], Some(cur)) if single == cur => "本群".to_string(),
                    ([single], _) => format!("群{single}"),
                    _ => "全部白名单群".to_string(),
                };
                match duration_secs {
                    Some(d) => format!(
                        "收到，{scope_label}先进入深睡暂停 {}（期间静默看群不发言，想提前叫我随时喊「醒醒」或发 /wake）",
                        format_duration_cn(d)
                    ),
                    None => format!(
                        "收到，{scope_label}先进入深睡暂停（期间静默看群不发言，直到你喊我「醒醒」或发 /wake 再开工）"
                    ),
                }
            }
            OwnerSleepCommand::Wake { target_group_id } => {
                let groups = match self
                    .resolve_target_groups(target_group_id.as_deref(), msg.group_id.as_deref())
                {
                    Ok(g) if !g.is_empty() => g,
                    Ok(_) => return "当前没有可唤醒的白名单群。".to_string(),
                    Err(e) => return e,
                };
                let mut snaps = Vec::new();
                for gid in &groups {
                    if let Ok(s) = self.store.wake_group_from_sleep(gid, now_ts, policy) {
                        snaps.push(s);
                    }
                }
                info!(groups = ?groups, "主人指令立即唤醒");
                if msg.scene == Scene::Group
                    && groups.len() == 1
                    && msg.group_id.as_deref() == groups.first().map(String::as_str)
                    && !snaps.is_empty()
                {
                    // 群内唤醒不输出“(当前体力 x/y 格)”系统数值面板，防止落入上下文后被模型念成出戏台词
                    return "醒了，刚群里聊的我都看着呢".to_string();
                }
                let lines: Vec<String> = snaps
                    .iter()
                    .map(|s| format_snapshot_line(s, snaps.len() > 1 || target_group_id.is_some()))
                    .collect();
                format!("已唤醒恢复在线~\n{}", lines.join("\n"))
            }
            OwnerSleepCommand::Status { target_group_id } => {
                let groups = match self
                    .resolve_target_groups(target_group_id.as_deref(), msg.group_id.as_deref())
                {
                    Ok(g) => g,
                    Err(e) => return e,
                };
                let mut lines = Vec::new();
                for gid in &groups {
                    if let Ok(s) = self.store.get_group_sleep_snapshot(gid, now_ts, policy) {
                        lines.push(format_snapshot_line(
                            &s,
                            groups.len() > 1 || target_group_id.is_some(),
                        ));
                    }
                }
                if let Ok(snap) = self.store.metrics_snapshot(now_ts) {
                    let hit_pct = if snap.input_tokens > 0 {
                        (snap.cache_hit_tokens as f64) * 100.0 / (snap.input_tokens as f64)
                    } else {
                        0.0
                    };
                    lines.push(format!(
                        "今日总览：{} 次调用（回复 {} / 静默 {}）| 缓存命中 {:.1}% | 估算 ¥{:.2}（发 /stats 看分群明细）",
                        snap.global_model_calls,
                        snap.actual_qq_replies,
                        snap.silent_no_replies,
                        hit_pct,
                        estimate_daily_cost_cny(&snap, self.cfg.cache_mode)
                    ));
                }
                if lines.is_empty() {
                    "暂无群休眠状态记录。".to_string()
                } else {
                    lines.join("\n")
                }
            }
            OwnerSleepCommand::Stats { target_group_id } => {
                self.format_owner_stats(target_group_id.as_deref(), msg.group_id.as_deref(), now_ts)
            }
            OwnerSleepCommand::Graph { target_group_id } => {
                self.format_owner_graph(target_group_id.as_deref(), msg.group_id.as_deref(), now_ts)
            }
            OwnerSleepCommand::DeepDistill { target_group_id } => {
                let (scope, gid) = match (target_group_id.as_deref(), msg.group_id.as_deref()) {
                    (Some(g), _) => {
                        if !self.cfg.allowed_group_ids.is_empty()
                            && !self.cfg.allowed_group_ids.contains(g)
                        {
                            return format!("群号 {g} 不在当前白名单中，已忽略操作。");
                        }
                        (format!("group_{g}"), Some(g.to_string()))
                    }
                    (None, Some(cur)) => (format!("group_{cur}"), Some(cur.to_string())),
                    (None, None) => (format!("private_{}", msg.sender_id), None),
                };
                let reply_target = msg.target_id().to_string();
                match self.spawn_deep_memory_redistill(
                    scope.clone(),
                    gid,
                    msg.scene,
                    reply_target,
                ) {
                    Ok(()) => format!(
                        "收到，已用旗舰模型启动 {scope} 的离线深度记忆重炼（对照近期证据清洗外号串台、流水账与重复笔记），完成后立刻汇报。"
                    ),
                    Err(err) => err,
                }
            }
        }
    }

    fn format_owner_graph(
        &self,
        explicit_gid: Option<&str>,
        current_gid: Option<&str>,
        now_ts: i64,
    ) -> String {
        if current_gid.is_some() {
            return "群关系图谱涉及成员互动分级，私聊发我 /graph 偷偷看吧~".to_string();
        }
        let target_gid = if let Some(gid) = explicit_gid {
            if !self.cfg.allowed_group_ids.is_empty() && !self.cfg.allowed_group_ids.contains(gid) {
                return format!("群 {gid} 不在当前白名单内，无法查询图谱。");
            }
            gid.to_string()
        } else {
            let mut active: Vec<&String> = self
                .cfg
                .allowed_group_ids
                .iter()
                .filter(|g| !self.cfg.mention_only_group_ids.contains(*g))
                .collect();
            active.sort();
            if let Some(first) = active.first() {
                (*first).clone()
            } else if let Some(any) = self.cfg.allowed_group_ids.iter().min() {
                any.clone()
            } else {
                return "当前未配置白名单群，无法生成图谱。".to_string();
            }
        };
        let mut excluded = self.cfg.peer_bot_qq.clone();
        excluded.extend(self.cfg.blocked_bot_qq.iter().cloned());
        match self.store.render_social_graph_report(
            &target_gid,
            self.cfg.bot_primary_name(),
            &excluded,
            30,
            now_ts,
        ) {
            Ok(report) => report,
            Err(err) => {
                warn!(group_id = %target_gid, error = %err, "生成群社交图谱报表失败");
                "生成社交图谱报表失败，请稍后重试。".to_string()
            }
        }
    }

    fn format_owner_stats(
        &self,
        explicit_gid: Option<&str>,
        current_gid: Option<&str>,
        now_ts: i64,
    ) -> String {
        let groups = match self.resolve_target_groups(explicit_gid, current_gid) {
            Ok(g) => g,
            Err(e) => return e,
        };
        let Ok(snap) = self.store.metrics_snapshot(now_ts) else {
            return "读取今日统计指标失败。".to_string();
        };
        let hit_pct = if snap.input_tokens > 0 {
            (snap.cache_hit_tokens as f64) * 100.0 / (snap.input_tokens as f64)
        } else {
            0.0
        };
        let mut lines = if current_gid.is_some() {
            // 群内执行 /stats 仅展示当前群账单摘要，避免公开暴露私聊调用数与全局人民币花费
            vec![format!(
                "【本群运维统计 {} | v{}】",
                snap.day_key,
                env!("CARGO_PKG_VERSION")
            )]
        } else {
            vec![
                format!(
                    "【今日运维账单 {} | v{}】",
                    snap.day_key,
                    env!("CARGO_PKG_VERSION")
                ),
                format!(
                    "总调用：{}（私聊 {} / 群聊 {} | 回复 {} / 静默 {} / 失败 {}）",
                    snap.global_model_calls,
                    snap.private_model_calls,
                    snap.group_model_calls,
                    snap.actual_qq_replies,
                    snap.silent_no_replies,
                    snap.model_failures
                ),
                format!(
                    "Token：入 {:.1}k（命中 {:.1}k / {:.1}%）出 {:.1}k | 记忆折提 {} 次 | 语音 {} 条 | 视频 {} 次 | 画图 {} 张 | 估算 ¥{:.2}",
                    snap.input_tokens as f64 / 1000.0,
                    snap.cache_hit_tokens as f64 / 1000.0,
                    hit_pct,
                    snap.output_tokens as f64 / 1000.0,
                    snap.distill_calls,
                    snap.tts_replies,
                    snap.video_relay_calls,
                    snap.image_gen_calls,
                    estimate_daily_cost_cny(&snap, self.cfg.cache_mode)
                ),
            ]
        };

        if explicit_gid.is_none() && current_gid.is_none() && !self.cfg.owner_qq.is_empty() {
            let priv_scope = format!("private_{}", self.cfg.owner_qq);
            let psc = snap.per_scope.get(&priv_scope);
            let p_calls = psc.map(|s| s.calls).unwrap_or(0);
            let p_in = psc.map(|s| s.input_tokens).unwrap_or(0);
            let p_hit = psc.map(|s| s.cache_hit_tokens).unwrap_or(0);
            let p_pct = if p_in > 0 {
                (p_hit as f64) * 100.0 / (p_in as f64)
            } else {
                0.0
            };
            let p_ep = self.store.count_episodes(&priv_scope).unwrap_or(0);
            lines.push(format!(
                "- 私聊：{}次 | 命中{:.1}% | 胶囊{}条",
                p_calls, p_pct, p_ep
            ));
        }

        let policy = self.sleep_policy();
        for gid in &groups {
            let scope = format!("group_{gid}");
            let sc = snap.per_scope.get(&scope);
            let sc_calls = sc.map(|s| s.calls).unwrap_or(0);
            let sc_in = sc.map(|s| s.input_tokens).unwrap_or(0);
            let sc_hit = sc.map(|s| s.cache_hit_tokens).unwrap_or(0);
            let sc_pct = if sc_in > 0 {
                (sc_hit as f64) * 100.0 / (sc_in as f64)
            } else {
                0.0
            };
            let ep_cnt = self.store.count_episodes(&scope).unwrap_or(0);
            let sleep_brief = self
                .store
                .get_group_sleep_snapshot(gid, now_ts, policy)
                .map(|s| {
                    if s.deep_sleep_remaining_secs > 0 {
                        "深睡".to_string()
                    } else if s.light_sleep_remaining_secs > 0 {
                        "浅睡".to_string()
                    } else {
                        format!("体力{:.1}/{:.0}", s.stamina, s.stamina_max)
                    }
                })
                .unwrap_or_else(|_| "-".to_string());
            lines.push(format!(
                "- 群{gid}：{}次 | 命中{:.1}% | 胶囊{}条 | {sleep_brief}",
                sc_calls, sc_pct, ep_cnt
            ));
        }
        lines.join("\n")
    }

    pub(super) fn apply_sender_dismissal_guard(
        &self,
        msg: &NormalizedMessage,
        is_peer_bot: bool,
        is_reply_to_bot: bool,
        step_ts: i64,
    ) -> bool {
        let Some(gid) = msg.group_id.as_deref() else {
            return false;
        };
        if is_peer_bot {
            return false;
        }
        if msg.mention_bot || is_reply_to_bot || msg.name_matched {
            let is_owner = !self.cfg.owner_qq.is_empty() && msg.sender_id == self.cfg.owner_qq;
            if !is_owner && super::sleep_cmd::is_non_owner_dismissal(&msg.text) {
                self.buffer.mute_sender_ambient(gid, &msg.sender_id, step_ts, 1200);
                info!(
                    msg_id = %msg.platform_message_id,
                    sender_id = %msg.sender_id,
                    "群友明确表达驱赶/闭嘴，立即静默退避并开启 20 分钟个人冷静期"
                );
                let _ = self.store.update_state(
                    &msg.dedup_key,
                    "filtered",
                    Some("non_owner_dismissal_backoff"),
                    step_ts,
                );
                return true;
            }
            self.buffer.clear_sender_ambient_mute(gid, &msg.sender_id);
        } else if self.buffer.is_sender_ambient_muted(gid, &msg.sender_id, step_ts) {
            let _ = self.store.update_state(
                &msg.dedup_key,
                "filtered",
                Some("sender_ambient_muted"),
                step_ts,
            );
            return true;
        }
        false
    }
}
