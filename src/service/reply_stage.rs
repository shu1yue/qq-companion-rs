use super::dispatch::VoiceDispatchPlan;
use super::heuristics::{build_buffer_label, wants_explicit_remember, wants_explicit_voice};
use super::{BridgeService, DispatchedBatch};
use crate::formatter::{
    extract_spoken_tts_text, extract_voice_directive, sanitize_and_format_reply,
    strip_tts_expression_tags,
};
use crate::media::ResolvedImage;
use crate::models::{FormattedReply, NormalizedMessage, Scene, TriggerKind, VcpResult, VcpUsage};
use crate::store::ReservedQuotaGuard;
use crate::vcp::VcpCallError;
use tracing::{error, info, warn};

const EXPLICIT_TIMEOUT_FALLBACK_REPLY: &str = "刚才网线卡了一下没刷出来，你再喊我一句嘛";

impl BridgeService {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn handle_vcp_failure(
        &self,
        msg: &NormalizedMessage,
        trigger: TriggerKind,
        batch: &DispatchedBatch,
        call_err: VcpCallError,
        video_relay_usage: VcpUsage,
        quota_guard: &ReservedQuotaGuard,
        elapsed_ms: u64,
        done_ts: i64,
    ) {
        let mut combined_usage = call_err.partial_usage;
        if !video_relay_usage.is_empty() {
            combined_usage.add_assign(&video_relay_usage);
        }
        error!(
            msg_id = %msg.platform_message_id,
            scene = msg.scene.as_str(),
            elapsed_ms = elapsed_ms,
            partial_in = combined_usage.input_tokens,
            partial_out = combined_usage.output_tokens,
            error = %call_err.error,
            "调用 VCP 失败，已结清在途用量并还原用户冷却"
        );
        let scope = msg.session_key();
        let _ = self.store.mark_failed_with_usage(
            &msg.dedup_key,
            msg.scene,
            trigger,
            msg.target_id(),
            &msg.sender_id,
            Some(&scope),
            &combined_usage,
            "vcp_call_failed",
            done_ts,
            Some(quota_guard),
        );
        if quota_guard.consumed_stamina && self.cfg.enable_dynamic_sleep {
            if let Some(gid) = msg.group_id.as_deref() {
                let _ = self
                    .store
                    .refund_random_stamina(gid, done_ts, self.sleep_policy());
            }
        }

        // 明确 `@Bot` / 引用 Bot / 私聊 遇到超时或网络瞬断时，给一句自然软提示；内容风控 400 与 GroupRandom 静默
        let is_direct_call = msg.scene == Scene::Private
            || (trigger == TriggerKind::GroupMention && (msg.mention_bot || batch.is_reply_to_bot));
        if is_direct_call && call_err.error.is_timeout_or_transient() {
            let sleeping = msg
                .group_id
                .as_deref()
                .and_then(|gid| self.store.is_group_deep_sleeping(gid, done_ts).ok())
                .unwrap_or(false);
            if !sleeping {
                let _ = self
                    .ws_hub
                    .send_text_message(
                        msg.scene,
                        msg.target_id(),
                        EXPLICIT_TIMEOUT_FALLBACK_REPLY,
                        self.ws_ack_timeout,
                    )
                    .await;
            }
        }
    }

    pub(super) fn mark_batch_no_reply(
        &self,
        msg: &NormalizedMessage,
        trigger: TriggerKind,
        usage: &VcpUsage,
        quota_guard: &ReservedQuotaGuard,
        reason: &str,
        done_ts: i64,
    ) {
        let scope = msg.session_key();
        let _ = self.store.mark_no_reply_with_guard(
            &msg.dedup_key,
            msg.scene,
            trigger,
            msg.target_id(),
            &msg.sender_id,
            Some(&scope),
            usage,
            reason,
            done_ts,
            Some(quota_guard),
        );
        if quota_guard.consumed_stamina && self.cfg.enable_dynamic_sleep {
            if let Some(gid) = msg.group_id.as_deref() {
                let _ = self
                    .store
                    .refund_random_stamina(gid, done_ts, self.sleep_policy());
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn drop_if_stale_random_reply(
        &self,
        msg: &NormalizedMessage,
        trigger: TriggerKind,
        batch: &DispatchedBatch,
        vcp_ok: &VcpResult,
        quota_guard: &ReservedQuotaGuard,
        reserve_ts: i64,
        done_ts: i64,
        elapsed_ms: u64,
    ) -> bool {
        let is_ambient_implicit_followup = trigger == TriggerKind::GroupFollowUp
            && !batch.followup_was_active
            && !msg.name_matched
            && !batch.is_reply_to_bot
            && !msg.mention_bot;
        if trigger == TriggerKind::GroupRandom || is_ambient_implicit_followup {
            if let Some(gid) = msg.group_id.as_deref() {
                if self
                    .buffer
                    .sender_sent_at_other_since(gid, &msg.sender_id, msg.timestamp)
                {
                    info!(
                        msg_id = %msg.platform_message_id,
                        sender_id = %msg.sender_id,
                        trigger = trigger.as_str(),
                        elapsed_ms = elapsed_ms,
                        "未直呼回复生成期间同发信人紧接发出 @他人/同行Bot 追问，发送前静默弃发防抢答"
                    );
                    self.refund_generated_images(&vcp_ok.generated_images);
                    self.mark_batch_no_reply(
                        msg, trigger, &vcp_ok.usage, quota_guard, "sender_at_other_presend_dropped", done_ts,
                    );
                    return true;
                }
                if !batch.is_peer_bot
                    && self.buffer.has_peer_bot_reply_since(
                        gid,
                        msg.timestamp,
                        &self.cfg.peer_bot_qq,
                        &batch.coalesced_msg_ids,
                    )
                {
                    info!(
                        msg_id = %msg.platform_message_id,
                        trigger = trigger.as_str(),
                        elapsed_ms = elapsed_ms,
                        "未直呼回复生成期间同行 Bot 已先回复该话题，发送前静默弃发防重复科普"
                    );
                    self.refund_generated_images(&vcp_ok.generated_images);
                    self.mark_batch_no_reply(
                        msg, trigger, &vcp_ok.usage, quota_guard, "peer_bot_already_replied_presend_dropped", done_ts,
                    );
                    return true;
                }
                if trigger == TriggerKind::GroupRandom {
                    let newer_count =
                        self.buffer
                            .count_messages_since(gid, reserve_ts, &batch.coalesced_msg_ids);
                    if newer_count >= 7 || (elapsed_ms >= 40_000 && newer_count >= 3) {
                        info!(
                            msg_id = %msg.platform_message_id,
                            elapsed_ms = elapsed_ms,
                            newer_msgs = newer_count,
                            "主动冒泡回复生成期间群聊已刷过新话题，触发保鲜锁放弃发送"
                        );
                        self.refund_generated_images(&vcp_ok.generated_images);
                        self.mark_batch_no_reply(
                            msg, trigger, &vcp_ok.usage, quota_guard, "stale_random_reply_dropped", done_ts,
                        );
                        return true;
                    }
                }
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn handle_vcp_reply(
        &self,
        msg: &NormalizedMessage,
        trigger: TriggerKind,
        batch: &DispatchedBatch,
        effective_text: &str,
        resolved_images: &[ResolvedImage],
        consumed_img_ids: &[String],
        jev_wants_voice: bool,
        vcp_ok: VcpResult,
        quota_guard: &ReservedQuotaGuard,
        elapsed_ms: u64,
        done_ts: i64,
    ) {
        let voice_directive = extract_voice_directive(&vcp_ok.raw_text);
        let user_rejects_voice = super::heuristics::rejects_voice(effective_text);
        let explicit_voice_req = !user_rejects_voice
            && (jev_wants_voice || wants_explicit_voice(effective_text) || batch.has_voice_record);
        let model_wants_voice = !user_rejects_voice && voice_directive.wants_voice;

        match sanitize_and_format_reply(
            &voice_directive.cleaned_text,
            trigger,
            self.cfg.max_reply_segments,
            self.cfg.max_segment_chars,
            self.cfg.group_random_max_chars,
            &self.cfg.banned_cliches,
        ) {
            FormattedReply::Silent => {
                if trigger == TriggerKind::GroupRandom && !resolved_images.is_empty() {
                    self.mark_group_random_images_cooldown(
                        msg,
                        resolved_images,
                        super::context_stage::RANDOM_IMAGE_REJECTED_COOLDOWN_SECS,
                        done_ts,
                    );
                }
                self.close_followup_and_record_silent(
                    msg,
                    trigger,
                    &vcp_ok,
                    quota_guard,
                    "ai_silent_no_reply",
                    elapsed_ms,
                    done_ts,
                    false,
                );
            }
            FormattedReply::ClicheOrEssayVetoed(veto_reason) => {
                self.close_followup_and_record_silent(
                    msg,
                    trigger,
                    &vcp_ok,
                    quota_guard,
                    veto_reason,
                    elapsed_ms,
                    done_ts,
                    true,
                );
            }
            FormattedReply::MixedMarkerAnomaly => {
                self.close_followup_and_record_silent(
                    msg,
                    trigger,
                    &vcp_ok,
                    quota_guard,
                    "mixed_no_reply_anomaly_dropped",
                    elapsed_ms,
                    done_ts,
                    true,
                );
            }
            FormattedReply::EmptyAnomaly => {
                self.close_followup_and_record_silent(
                    msg,
                    trigger,
                    &vcp_ok,
                    quota_guard,
                    "empty_after_sanitize",
                    elapsed_ms,
                    done_ts,
                    true,
                );
            }
            FormattedReply::Reply(raw_segments) => {
                // 外发前终审深睡状态：在写 cached_reply_json 与消费图片之前拦截，彻底杜绝醒后“幽灵重发”与漏退体力/冷却！
                if let Some(gid) = msg.group_id.as_deref() {
                    if self
                        .store
                        .is_group_deep_sleeping(gid, self.now_ts())
                        .unwrap_or(false)
                    {
                        info!(
                            msg_id = %msg.platform_message_id,
                            group_id = gid,
                            "外发前终审命中主人深睡暂停，静默退额放弃发送在途回复"
                        );
                        self.close_followup_and_record_silent(
                            msg,
                            trigger,
                            &vcp_ok,
                            quota_guard,
                            "group_deep_sleep_pre_send",
                            elapsed_ms,
                            done_ts,
                            false,
                        );
                        return;
                    }
                }
                // 仅在真正准备回复时才标记关联图片已消费，避免 <NO_REPLY> 静默跳过时误把刚发出的未配文截图吃掉
                if !consumed_img_ids.is_empty() {
                    if let Some(gid) = msg.group_id.as_deref() {
                        self.buffer.mark_images_consumed(gid, consumed_img_ids);
                    }
                }
                self.send_and_finalize_reply(
                    msg,
                    trigger,
                    batch,
                    effective_text,
                    resolved_images,
                    raw_segments,
                    explicit_voice_req,
                    model_wants_voice,
                    voice_directive.instruction,
                    vcp_ok,
                    quota_guard,
                    elapsed_ms,
                    done_ts,
                )
                .await;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn close_followup_and_record_silent(
        &self,
        msg: &NormalizedMessage,
        trigger: TriggerKind,
        vcp_ok: &VcpResult,
        quota_guard: &ReservedQuotaGuard,
        reason: &str,
        elapsed_ms: u64,
        done_ts: i64,
        is_warn: bool,
    ) {
        if let Some(gid) = msg.group_id.as_deref() {
            self.buffer.record_followup_silent(gid);
        }
        self.refund_generated_images(&vcp_ok.generated_images);
        if is_warn {
            warn!(
                msg_id = %msg.platform_message_id,
                scene = msg.scene.as_str(),
                trigger = trigger.as_str(),
                reason = reason,
                "回复未外发（命中拦截/清洗异常，已转为静默）"
            );
        } else {
            info!(
                msg_id = %msg.platform_message_id,
                scene = msg.scene.as_str(),
                trigger = trigger.as_str(),
                model = %vcp_ok.model,
                in_tokens = vcp_ok.usage.input_tokens,
                out_tokens = vcp_ok.usage.output_tokens,
                cache_hit = vcp_ok.usage.cache_hit_tokens,
                elapsed_ms = elapsed_ms,
                "AI 选择安静旁观（<NO_REPLY>/WAIT），不发往 QQ"
            );
        }
        self.mark_batch_no_reply(msg, trigger, &vcp_ok.usage, quota_guard, reason, done_ts);
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_and_finalize_reply(
        &self,
        msg: &NormalizedMessage,
        trigger: TriggerKind,
        batch: &DispatchedBatch,
        effective_text: &str,
        resolved_images: &[ResolvedImage],
        raw_segments: Vec<String>,
        explicit_voice_req: bool,
        model_wants_voice: bool,
        voice_instruction: Option<String>,
        vcp_ok: VcpResult,
        quota_guard: &ReservedQuotaGuard,
        elapsed_ms: u64,
        done_ts: i64,
    ) {
        let speech_text = extract_spoken_tts_text(&raw_segments);
        let cleaned_segments: Vec<String> = raw_segments
            .iter()
            .map(|s| strip_tts_expression_tags(s))
            .filter(|s| !s.is_empty())
            .collect();
        let segments = if cleaned_segments.is_empty() {
            raw_segments
        } else {
            cleaned_segments
        };
        if let Some(gid) = msg.group_id.as_deref() {
            let joined = segments.join("");
            if self.buffer.has_recent_duplicate_self_reply(gid, &joined, done_ts, 120) {
                self.close_followup_and_record_silent(
                    msg, trigger, &vcp_ok, quota_guard, "duplicate_self_reply_dropped",
                    elapsed_ms, done_ts, true,
                );
                return;
            }
        }
        let voice_plan = if self.cfg.enable_tts && (explicit_voice_req || model_wants_voice) {
            Some(VoiceDispatchPlan {
                speech_text,
                instruction: voice_instruction,
                explicit: explicit_voice_req,
            })
        } else {
            None
        };

        let scope = msg.session_key();
        let _ = self.store.record_model_segments_for_scope_on_day(
            &msg.dedup_key,
            Some(&scope),
            &segments,
            &vcp_ok.usage,
            true,
            quota_guard.reserve_ts,
            done_ts,
        );

        let allow_open_followup = !batch.is_peer_bot;
        let reply_to_msg_id =
            self.slow_video_reply_quote_id(msg, batch, &vcp_ok, quota_guard.reserve_ts);
        let outcome = self
            .dispatch_segments(
                msg,
                Some(trigger),
                allow_open_followup,
                batch.followup_was_active,
                &segments,
                voice_plan,
                reply_to_msg_id,
                &vcp_ok.generated_images,
                quota_guard.reserve_ts,
                done_ts,
            )
            .await;
        match outcome {
            super::dispatch::DispatchOutcome::AbortedPreSendSleep => {
                // Usage 已在第 360 行记入，此处传空 usage 与 scope=None 避免双算，同时退还随机体力/冷却并记静默
                if let Some(gid) = msg.group_id.as_deref() {
                    self.buffer.record_followup_silent(gid);
                    if quota_guard.consumed_stamina {
                        let _ = self.store.refund_random_stamina(gid, done_ts, self.sleep_policy());
                    }
                }
                let _ = self.store.mark_no_reply_with_guard(
                    &msg.dedup_key,
                    msg.scene,
                    trigger,
                    msg.target_id(),
                    &msg.sender_id,
                    None,
                    &crate::models::VcpUsage::default(),
                    "group_deep_sleep_pre_send",
                    done_ts,
                    Some(quota_guard),
                );
            }
            super::dispatch::DispatchOutcome::WsFailed { sent_count } => {
                if sent_count == 0 {
                    if let Some(gid) = msg.group_id.as_deref() {
                        if quota_guard.consumed_stamina {
                            let _ =
                                self.store.refund_random_stamina(gid, done_ts, self.sleep_policy());
                        }
                    }
                    let _ = self.store.refund_ws_zero_sent_quota(
                        msg.scene,
                        trigger,
                        msg.target_id(),
                        &msg.sender_id,
                        quota_guard,
                    );
                }
            }
            super::dispatch::DispatchOutcome::Sent
            | super::dispatch::DispatchOutcome::SentInterruptedBySleep => {
                self.finalize_sent_reply(
                    msg,
                    trigger,
                    batch,
                    effective_text,
                    resolved_images,
                    &segments,
                    &vcp_ok,
                    outcome == super::dispatch::DispatchOutcome::SentInterruptedBySleep,
                    elapsed_ms,
                    done_ts,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_sent_reply(
        &self,
        msg: &NormalizedMessage,
        trigger: TriggerKind,
        batch: &DispatchedBatch,
        effective_text: &str,
        resolved_images: &[ResolvedImage],
        segments: &[String],
        vcp_ok: &VcpResult,
        interrupted_by_sleep: bool,
        elapsed_ms: u64,
        done_ts: i64,
    ) {
        let scope = msg.session_key();
        if msg.scene == Scene::Private {
            let joined = segments.join("\n");
            let raw_for_history = if batch.has_voice_record || batch.coalesced_lines.len() > 1 {
                effective_text
            } else {
                msg.text.as_str()
            };
            let user_turn_summary =
                build_buffer_label(raw_for_history, !resolved_images.is_empty(), false);
            let _ = self
                .store
                .append_private_exchange(&scope, &user_turn_summary, &joined, done_ts);
        }
        if trigger == TriggerKind::GroupRandom && !resolved_images.is_empty() {
            self.mark_group_random_images_cooldown(
                msg,
                resolved_images,
                super::context_stage::RANDOM_IMAGE_REPLIED_COOLDOWN_SECS,
                done_ts,
            );
        }
        if batch.is_peer_bot {
            if let Some(gid) = msg.group_id.as_deref() {
                self.buffer.mark_peer_bot_chime(gid, done_ts);
            }
        }
        if !interrupted_by_sleep
            && trigger == TriggerKind::GroupRandom
            && self.cfg.enable_dynamic_sleep
        {
            if let Some(gid) = msg.group_id.as_deref() {
                if let Ok(Some(sleep_secs)) =
                    self.store
                        .record_sent_random_chime(gid, done_ts, self.sleep_policy())
                {
                    info!(
                        group_id = gid,
                        sleep_secs = sleep_secs,
                        "短时主动插话触发过热/耗尽体力，自动进入动态浅睡回蓝（@ 仍必醒）"
                    );
                }
            }
        }
        info!(
            msg_id = %msg.platform_message_id,
            scene = msg.scene.as_str(),
            trigger = trigger.as_str(),
            model = %vcp_ok.model,
            segments = segments.len(),
            in_tokens = vcp_ok.usage.input_tokens,
            out_tokens = vcp_ok.usage.output_tokens,
            cache_hit = vcp_ok.usage.cache_hit_tokens,
            cache_miss = vcp_ok.usage.cache_miss_tokens,
            cache_write = vcp_ok.usage.cache_write_tokens,
            relay_in = vcp_ok.usage.relay_input_tokens,
            elapsed_ms = elapsed_ms,
            "成功生成并发送 QQ 回复"
        );
        if self.cfg.enable_long_term_memory {
            let explicit_rem = wants_explicit_remember(effective_text);
            if msg.scene == Scene::Private {
                self.note_private_message_for_memory(
                    &scope,
                    &msg.sender_id,
                    &msg.sender_name,
                    explicit_rem,
                );
            } else if explicit_rem {
                if let Some(gid) = msg.group_id.clone() {
                    self.spawn_group_memory_distill(scope, gid, true);
                }
            }
        }
    }
}
