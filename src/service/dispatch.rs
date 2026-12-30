use super::heuristics::{build_forward_nodes, is_text_suitable_for_tts};
use super::BridgeService;
use crate::buffer::{BufferedGroupEntry, WindowTrimEvent};
use crate::formatter::strip_tts_expression_tags;
use crate::models::{GeneratedImageAttachment, NormalizedMessage, Scene, TriggerKind};
use crate::util::truncate_chars;
use crate::ws::WsDispatchError;
use std::time::Duration;
use tracing::{error, info, warn};

#[derive(Debug, Clone)]
pub(super) struct VoiceDispatchPlan {
    pub(super) speech_text: String,
    pub(super) instruction: Option<String>,
    pub(super) explicit: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DispatchOutcome {
    Sent,
    SentInterruptedBySleep,
    AbortedPreSendSleep,
    WsFailed { sent_count: u64 },
}

impl BridgeService {
    fn abort_pre_send_if_sleeping(&self, msg: &NormalizedMessage, now_ts: i64, log_first: bool) -> bool {
        if !self.is_group_sleeping_now(msg.group_id.as_deref()) {
            return false;
        }
        if log_first {
            info!(
                msg_id = %msg.platform_message_id,
                group_id = msg.group_id.as_deref().unwrap_or(""),
                "外发前命中主人深睡暂停，放弃发送并清空待发缓存"
            );
        }
        let _ = self.store.update_cached_reply_segments(&msg.dedup_key, &[], now_ts);
        let _ = self.store.update_state(
            &msg.dedup_key,
            "filtered",
            Some("group_deep_sleep_pre_send"),
            now_ts,
        );
        true
    }

    /// 慢视频中继期间若群聊已有后续新发言，首段文本保留 QQ 原消息引用，避免回复落到无关新话题下方造成视觉错位。
    pub(super) fn slow_video_reply_quote_id<'a>(
        &self,
        msg: &'a NormalizedMessage,
        batch: &super::DispatchedBatch,
        vcp_ok: &crate::models::VcpResult,
        reserve_ts: i64,
    ) -> Option<&'a str> {
        if msg.scene != Scene::Group || vcp_ok.usage.relay_input_tokens == 0 {
            return None;
        }
        let gid = msg.group_id.as_deref()?;
        let rid = msg.platform_message_id.trim();
        if rid.is_empty() {
            return None;
        }
        let anchor_ts = msg.timestamp.min(reserve_ts);
        let newer = self
            .buffer
            .count_messages_since(gid, anchor_ts, &batch.coalesced_msg_ids);
        (newer >= 1).then_some(rid)
    }

    pub(super) fn refund_generated_images(&self, images: &[GeneratedImageAttachment]) {
        for img in images {
            let _ = self.store.refund_image_gen_slot(&img.guard);
        }
    }

    async fn dispatch_generated_images(
        &self,
        msg: &NormalizedMessage,
        images: &[GeneratedImageAttachment],
        now_ts: i64,
        sent_message_ids: &mut Vec<String>,
    ) {
        for (idx, img) in images.iter().enumerate() {
            if self.is_group_sleeping_now(msg.group_id.as_deref()) {
                let _ = self.store.refund_image_gen_slot(&img.guard);
                continue;
            }
            let send_res = match self
                .ws_hub
                .send_image_message(msg.scene, msg.target_id(), &img.image_url, self.ws_ack_timeout)
                .await
            {
                Ok(mid) => Ok(mid),
                Err(WsDispatchError::OneBotRejected { .. }) => {
                    warn!(
                        msg_id = %msg.platform_message_id,
                        "NapCat 直拉生成图 URL 被拒，自动下载转 base64 兜底重发"
                    );
                    match self.vcp.download_generated_image_base64(&img.image_url).await {
                        Ok(b64_uri) => {
                            self.ws_hub
                                .send_image_message(
                                    msg.scene,
                                    msg.target_id(),
                                    &b64_uri,
                                    self.ws_ack_timeout,
                                )
                                .await
                        }
                        Err(dl_err) => {
                            warn!(error = %dl_err, "下载生成图转 base64 兜底失败");
                            Err(WsDispatchError::OneBotRejected {
                                status: "download_fallback_failed".to_string(),
                                retcode: -1,
                            })
                        }
                    }
                }
                Err(other) => Err(other),
            };
            match send_res {
                Ok(maybe_msg_id) => {
                    let bot_msg_id = maybe_msg_id
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("bot-img-{now_ts}-{}", idx + 1));
                    sent_message_ids.push(bot_msg_id.clone());
                    if let Some(gid) = msg.group_id.as_deref() {
                        self.record_bot_outbound(gid, &bot_msg_id, "[生成图片]", now_ts);
                    }
                }
                Err(err) => {
                    let _ = self.store.refund_image_gen_slot(&img.guard);
                    warn!(
                        msg_id = %msg.platform_message_id,
                        error = %err,
                        "发送生成的 QQ 图片失败，已自动退还当日生图配额"
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_segments(
        &self,
        msg: &NormalizedMessage,
        trigger: Option<TriggerKind>,
        allow_open_followup: bool,
        in_existing_followup: bool,
        segments: &[String],
        voice_plan: Option<VoiceDispatchPlan>,
        reply_to_msg_id: Option<&str>,
        generated_images: &[GeneratedImageAttachment],
        day_ts: i64,
        now_ts: i64,
    ) -> DispatchOutcome {
        if self.abort_pre_send_if_sleeping(msg, now_ts, true) {
            self.refund_generated_images(generated_images);
            return DispatchOutcome::AbortedPreSendSleep;
        }

        let mut sent_count = 0u64;
        let mut sent_message_ids: Vec<String> = Vec::with_capacity(segments.len());
        let mut interrupted_by_sleep = false;

        let sent_as_forward = self
            .try_send_forward_card(msg, segments, now_ts, &mut sent_count, &mut sent_message_ids)
            .await;

        let sent_as_voice = if !sent_as_forward {
            if let Some(plan) = voice_plan {
                self.try_send_voice_record(
                    msg,
                    segments,
                    plan,
                    now_ts,
                    &mut sent_count,
                    &mut sent_message_ids,
                )
                .await
            } else {
                false
            }
        } else {
            false
        };

        if !sent_as_forward && !sent_as_voice {
            // TTS 合成期间若主人下发深睡，不可再回落发文字，必须按发送前深睡中止退额
            if self.abort_pre_send_if_sleeping(msg, now_ts, false) {
                self.refund_generated_images(generated_images);
                return DispatchOutcome::AbortedPreSendSleep;
            }
            let inter_seg_delay = (msg.scene == Scene::Group && self.cfg.group_debounce_ms > 0)
                || (msg.scene == Scene::Private && self.cfg.private_debounce_ms > 0);

            for (idx, seg) in segments.iter().enumerate() {
                if idx > 0 {
                    if inter_seg_delay {
                        tokio::time::sleep(Duration::from_millis(1200)).await;
                    }
                    if self.is_group_sleeping_now(msg.group_id.as_deref()) {
                        info!(
                            msg_id = %msg.platform_message_id,
                            sent_so_far = sent_count,
                            "多段发送中途命中主人深睡，中止剩余段落"
                        );
                        let _ = self.store.update_cached_reply_segments(&msg.dedup_key, &[], now_ts);
                        interrupted_by_sleep = true;
                        break;
                    }
                }
                let seg_reply_id = if idx == 0 { reply_to_msg_id } else { None };
                match self
                    .ws_hub
                    .send_text_message_with_reply(
                        msg.scene,
                        msg.target_id(),
                        seg,
                        seg_reply_id,
                        self.ws_ack_timeout,
                    )
                    .await
                {
                    Ok(maybe_msg_id) => {
                        sent_count += 1;
                        let bot_msg_id = maybe_msg_id
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| format!("bot-reply-{now_ts}-{sent_count}"));
                        sent_message_ids.push(bot_msg_id.clone());
                        if let Some(gid) = msg.group_id.as_deref() {
                            self.record_bot_outbound(gid, &bot_msg_id, seg, now_ts);
                        }
                    }
                    Err(err) => {
                        error!(
                            msg_id = %msg.platform_message_id,
                            sent_so_far = sent_count,
                            error = %err,
                            "通过 NapCat 发送 QQ 消息失败（已仅保留尚未发出的剩余分段缓存，防重发时重复发第 1 段）"
                        );
                        if sent_count > 0 {
                            self.record_group_reply_window(
                                msg, trigger, &sent_message_ids, false, in_existing_followup, now_ts,
                            );
                        }
                        let _ = self.store.update_cached_reply_segments(
                            &msg.dedup_key, &segments[idx..], now_ts,
                        );
                        let _ = self.store.mark_pre_model_failed(
                            &msg.dedup_key, "ws_send_failed", now_ts,
                        );
                        self.refund_generated_images(generated_images);
                        return DispatchOutcome::WsFailed { sent_count };
                    }
                }
            }
        }

        if !generated_images.is_empty() && !interrupted_by_sleep {
            self.dispatch_generated_images(msg, generated_images, now_ts, &mut sent_message_ids)
                .await;
        } else if !generated_images.is_empty() {
            self.refund_generated_images(generated_images);
        }

        self.record_group_reply_window(
            msg,
            trigger,
            &sent_message_ids,
            allow_open_followup && !interrupted_by_sleep,
            in_existing_followup,
            now_ts,
        );

        let _ = self
            .store
            .mark_replied_on_day(&msg.dedup_key, 1, day_ts, now_ts);
        if interrupted_by_sleep {
            DispatchOutcome::SentInterruptedBySleep
        } else {
            DispatchOutcome::Sent
        }
    }

    fn record_group_reply_window(
        &self,
        msg: &NormalizedMessage,
        trigger: Option<TriggerKind>,
        sent_message_ids: &[String],
        open_followup: bool,
        in_existing_followup: bool,
        now_ts: i64,
    ) {
        if let (Some(gid), Some(trig)) = (msg.group_id.as_deref(), trigger) {
            self.buffer.record_bot_reply(
                gid,
                &msg.sender_id,
                sent_message_ids,
                now_ts,
                self.cfg.group_followup_window_seconds,
                self.cfg.group_followup_max_turns,
                self.cfg.group_burst_cooldown_seconds,
                trig,
                open_followup,
                in_existing_followup,
            );
        }
    }

    fn is_group_sleeping_now(&self, group_id: Option<&str>) -> bool {
        group_id
            .and_then(|gid| self.store.is_group_deep_sleeping(gid, self.now_ts()).ok())
            .unwrap_or(false)
    }

    async fn try_send_forward_card(
        &self,
        msg: &NormalizedMessage,
        segments: &[String],
        now_ts: i64,
        sent_count: &mut u64,
        sent_message_ids: &mut Vec<String>,
    ) -> bool {
        let total_chars: usize = segments.iter().map(|s| s.chars().count()).sum();
        let fold_threshold = match msg.scene {
            Scene::Group => self.cfg.forward_fold_chars,
            Scene::Private => self.cfg.forward_fold_chars.saturating_mul(2),
        };
        if fold_threshold == 0 || total_chars < fold_threshold {
            return false;
        }
        let nodes = build_forward_nodes(segments);
        if nodes.is_empty() {
            return false;
        }
        let bot_name = self.cfg.bot_primary_name();
        let full_text = segments.join("\n");
        let preview = truncate_chars(
            full_text
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("详细回复"),
            36,
        );
        match self
            .ws_hub
            .send_forward_message(
                msg.scene,
                msg.target_id(),
                &self.cfg.bot_qq,
                bot_name,
                &nodes,
                &preview,
                self.ws_ack_timeout,
            )
            .await
        {
            Ok(maybe_msg_id) => {
                *sent_count = 1;
                let bot_msg_id = maybe_msg_id
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("bot-fwd-{now_ts}"));
                sent_message_ids.push(bot_msg_id.clone());
                if let Some(gid) = msg.group_id.as_deref() {
                    // 保留最多 600 字（超长取前 420 + 尾 160），防止群友 15 秒内追问第 2/3 点时当场失忆
                    let flat = full_text.replace('\n', " ");
                    let buf_preview = if flat.chars().count() <= 600 {
                        flat
                    } else {
                        let head = truncate_chars(&flat, 420);
                        let tail: String = flat
                            .chars()
                            .rev()
                            .take(160)
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .collect();
                        format!("{head} …… {tail}")
                    };
                    let folded_label = format!("[折叠详细回复] {buf_preview}");
                    self.record_bot_outbound(gid, &bot_msg_id, &folded_label, now_ts);
                }
                info!(
                    msg_id = %msg.platform_message_id,
                    scene = msg.scene.as_str(),
                    total_chars = total_chars,
                    nodes = nodes.len(),
                    "长回复已自动打包为 QQ 折叠聊天记录卡片发送"
                );
                true
            }
            Err(err) => {
                warn!(
                    msg_id = %msg.platform_message_id,
                    error = %err,
                    "发送 QQ 折叠聊天记录卡片失败，自动回退为普通分段消息"
                );
                false
            }
        }
    }

    async fn try_send_voice_record(
        &self,
        msg: &NormalizedMessage,
        segments: &[String],
        plan: VoiceDispatchPlan,
        now_ts: i64,
        sent_count: &mut u64,
        sent_message_ids: &mut Vec<String>,
    ) -> bool {
        let display_joined = segments.join("，");
        let spoken_chars = strip_tts_expression_tags(&plan.speech_text).chars().count();
        if !is_text_suitable_for_tts(
            &plan.speech_text,
            spoken_chars,
            self.cfg.tts_max_chars,
            plan.explicit,
        ) {
            return false;
        }
        let Ok(Some(tts_guard)) = self.store.try_reserve_tts_slot(
            &msg.session_key(),
            plan.explicit,
            self.cfg.tts_daily_limit,
            self.cfg.tts_cooldown_seconds,
            spoken_chars as u64,
            now_ts,
        ) else {
            return false;
        };

        match self
            .vcp
            .synthesize_speech_base64(&plan.speech_text, plan.instruction.as_deref())
            .await
        {
            Ok(audio_uri) => {
                if self.is_group_sleeping_now(msg.group_id.as_deref()) {
                    let _ = self.store.refund_tts_slot(&tts_guard);
                    return false;
                }
                match self
                    .ws_hub
                    .send_record_message(msg.scene, msg.target_id(), &audio_uri, self.ws_ack_timeout)
                    .await
                {
                    Ok(maybe_msg_id) => {
                        *sent_count = 1;
                        let bot_msg_id = maybe_msg_id
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| format!("bot-tts-{now_ts}"));
                        sent_message_ids.push(bot_msg_id.clone());
                        if let Some(gid) = msg.group_id.as_deref() {
                            let voice_label = format!("[语音] {display_joined}");
                            self.record_bot_outbound(gid, &bot_msg_id, &voice_label, now_ts);
                        }
                        info!(
                            msg_id = %msg.platform_message_id,
                            scene = msg.scene.as_str(),
                            tts_model = %self.cfg.tts_model,
                            tts_voice = %self.cfg.tts_voice_id,
                            spoken_chars = spoken_chars,
                            explicit = plan.explicit,
                            "成功合成并发送 QQ 语音条"
                        );
                        true
                    }
                    Err(err) => {
                        let _ = self.store.refund_tts_slot(&tts_guard);
                        warn!(
                            msg_id = %msg.platform_message_id,
                            error = %err,
                            "发送 QQ 语音条失败，已退还配额与冷却并回退为文字消息"
                        );
                        false
                    }
                }
            }
            Err(err) => {
                let _ = self.store.refund_tts_slot(&tts_guard);
                warn!(
                    msg_id = %msg.platform_message_id,
                    error = %err,
                    "调用百炼 TTS 合成失败，已退还配额与冷却并回退为文字消息"
                );
                false
            }
        }
    }

    pub(super) fn record_bot_outbound(&self, gid: &str, bot_msg_id: &str, content: &str, now_ts: i64) {
        let db_id = self
            .store
            .append_group_recent_message(
                gid,
                bot_msg_id,
                &self.cfg.bot_qq,
                "我自己",
                now_ts,
                content,
                true,
                self.cfg.group_window_max.max(300),
            )
            .unwrap_or(0);
        let _ = self
            .store
            .record_social_message(gid, crate::store::BOT_RELATION_NODE, now_ts, false);
        if let Some(trim_ev) = self.buffer.push(
            gid,
            BufferedGroupEntry {
                db_id,
                message_id: bot_msg_id.to_string(),
                sender_id: self.cfg.bot_qq.clone(),
                sender_name: "我自己".to_string(),
                timestamp: now_ts,
                content: content.to_string(),
                images: Vec::new(),
                images_consumed: true,
                is_bot_self: true,
            },
        ) {
            self.handle_group_window_trim(gid, &trim_ev, now_ts);
        }
    }

    /// 分块热窗整块裁切联动：持久化 `window_start_id` -> 仅标脏 Layer 1b 胶囊/自述（绝不击穿 Layer 1a 稳态前缀缓存）-> 触发溢出段胶囊折叠！
    pub(super) fn handle_group_window_trim(
        &self,
        gid: &str,
        trim_ev: &WindowTrimEvent,
        now_ts: i64,
    ) {
        let scope = format!("group_{gid}");
        if trim_ev.new_window_start_id > 0 {
            let _ = self
                .store
                .update_window_start_id(&scope, trim_ev.new_window_start_id, now_ts);
        }
        // Layer 1a/1b 解耦保护：热窗裁切仅影响窗口外自述与阶段胶囊（Layer 1b），绝不顺带强刷 Layer 1a 档案前缀缓存！
        // 若即将触发溢出胶囊折叠，则把 Layer 1b 刷新延后到折叠落盘时一次性完成，避免裁切前+落盘后双重击穿前缀缓存。
        let will_fold = self.cfg.enable_long_term_memory && trim_ev.trimmed_upper_id > 0;
        if !will_fold {
            self.mark_episodes_dirty(&scope);
        }
        info!(
            group_id = gid,
            trimmed = trim_ev.trimmed_count,
            new_window_start_id = trim_ev.new_window_start_id,
            trimmed_upper_id = trim_ev.trimmed_upper_id,
            "群聊热窗触顶整块裁切，已持久化新窗口起点并触发溢出胶囊折叠"
        );
        if will_fold {
            self.spawn_overflow_episode_fold(scope, Some(gid.to_string()), trim_ev.trimmed_upper_id);
        }
    }
}
