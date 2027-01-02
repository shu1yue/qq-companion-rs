use super::debounce::PendingJevEntry;
use super::heuristics::{attach_thread_markers, build_media_label};
use super::BridgeService;
use crate::buffer::BufferedGroupEntry;
use crate::models::{MediaAttachment, MediaKind, NormalizedMessage, Scene, TriggerKind};
use crate::policy::{evaluate_pre_filter, FilterDecision};
use crate::store::EventRegistration;
use tracing::{error, info};

#[derive(Default)]
struct InboundContext {
    quoted_summary: Option<String>,
    quoted_images: Vec<MediaAttachment>,
    is_reply_to_bot: bool,
    in_burst_cd: bool,
    followup_prob: Option<f64>,
    resolved_at_others: Vec<String>,
}

impl BridgeService {
    pub async fn process_message(&self, mut msg: NormalizedMessage) {
        let now_ts = self.now_ts();

        if let FilterDecision::Ignore(reason) = evaluate_pre_filter(&msg, &self.cfg, now_ts) {
            if reason == "stale_message_ttl" {
                info!(
                    msg_id = %msg.platform_message_id,
                    scene = msg.scene.as_str(),
                    "丢弃重连补发的过期消息"
                );
            }
            return;
        }

        if !self.register_inbound_or_redeliver(&msg, now_ts).await {
            return;
        }

        let step_ts = self.now_ts();
        let is_peer_bot =
            msg.scene == Scene::Group && self.cfg.peer_bot_qq.contains(&msg.sender_id);

        // 纯合并转发（未附带文字、未 @ 机器人）静默展开写入群聊上下文，不盲目触发随机抢答
        let Some((direct_trigger, eligible_for_random, eligible_for_followup)) =
            self.expand_and_reeval_pre_filter(&mut msg, now_ts).await
        else {
            return;
        };

        let msg_image_attachments: Vec<MediaAttachment> = if self.cfg.enable_image {
            msg.media
                .iter()
                .filter(|m| m.kind == MediaKind::Image)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let mut direct_trigger = direct_trigger;
        let mut eligible_for_random = eligible_for_random;
        let has_voice_record =
            self.cfg.enable_asr && msg.media.iter().any(|m| m.kind == MediaKind::Record);
        let has_video_attachment =
            self.cfg.enable_video && msg.media.iter().any(|m| m.kind == MediaKind::Video);

        self.pre_transcribe_group_voice_if_needed(
            &mut msg,
            has_voice_record,
            &mut direct_trigger,
            &mut eligible_for_random,
        )
        .await;

        let bili_pending = self.register_inbound_media_immediate(&mut msg, step_ts);

        let ctx = self
            .prepare_inbound_context(
                &msg,
                is_peer_bot,
                &msg_image_attachments,
                has_voice_record,
                step_ts,
            )
            .await;

        // 入队锁序后再异步富化 B 站元数据并原地更新缓冲与落库内容（修复 P0-9 乱序）
        self.enrich_bili_meta_after_buffer(
            &mut msg,
            bili_pending,
            ctx.quoted_summary.as_deref(),
            &ctx.resolved_at_others,
            &msg_image_attachments,
            has_voice_record,
            step_ts,
        )
        .await;

        if self
            .try_handle_owner_sleep_command(&msg, ctx.is_reply_to_bot, step_ts)
            .await
        {
            return;
        }
        if let Some(gid) = msg.group_id.as_deref() {
            if self
                .store
                .is_group_deep_sleeping(gid, step_ts)
                .unwrap_or(false)
            {
                let _ = self.store.update_state(
                    &msg.dedup_key,
                    "filtered",
                    Some("group_deep_sleep"),
                    step_ts,
                );
                return;
            }
        }
        if is_peer_bot && !msg.mention_bot && !ctx.is_reply_to_bot {
            self.handle_peer_bot_ingress(
                msg,
                ctx.in_burst_cd,
                ctx.quoted_summary,
                ctx.quoted_images,
                ctx.resolved_at_others,
                &msg_image_attachments,
                has_voice_record,
                step_ts,
            )
            .await;
            return;
        }
        if self.handle_explicit_at_other_or_meta_guard(&msg, ctx.is_reply_to_bot, step_ts) {
            return;
        }
        if self.apply_sender_dismissal_guard(&msg, is_peer_bot, ctx.is_reply_to_bot, step_ts) {
            return;
        }

        self.dispatch_or_queue_trigger(
            msg,
            direct_trigger,
            eligible_for_random,
            eligible_for_followup,
            is_peer_bot,
            ctx.is_reply_to_bot,
            ctx.in_burst_cd,
            ctx.followup_prob,
            ctx.quoted_summary,
            ctx.quoted_images,
            ctx.resolved_at_others,
            msg_image_attachments,
            has_voice_record,
            has_video_attachment,
            step_ts,
        )
        .await;
    }

    async fn prepare_inbound_context(
        &self,
        msg: &NormalizedMessage,
        is_peer_bot: bool,
        msg_image_attachments: &[MediaAttachment],
        has_voice_record: bool,
        step_ts: i64,
    ) -> InboundContext {
        let scope = msg.session_key();
        if let Some(gid) = msg.group_id.clone() {
            let q = self
                .resolve_quoted_message(&gid, &scope, msg.reply_to_message_id.as_deref(), step_ts)
                .await;
            let resolved_at_others: Vec<String> = msg
                .mentioned_targets
                .iter()
                .map(|raw_t| self.buffer.resolve_qq_name(&gid, raw_t))
                .collect();
            let in_burst_cd = self.buffer.is_in_burst_cooldown(&gid, step_ts);
            let followup_prob = self.buffer.current_followup_prob(
                &gid,
                step_ts,
                &self.cfg.group_followup_probs,
            );
            self.buffer_and_persist_group_msg(
                &gid,
                msg,
                is_peer_bot,
                q.is_reply_to_bot,
                q.summary.as_deref(),
                &resolved_at_others,
                msg_image_attachments,
                has_voice_record,
                step_ts,
            );
            InboundContext {
                quoted_summary: q.summary,
                quoted_images: q.images,
                is_reply_to_bot: q.is_reply_to_bot,
                in_burst_cd,
                followup_prob,
                resolved_at_others,
            }
        } else if msg.reply_to_message_id.is_some() {
            // 私聊同样通过 OneBot get_msg 解析引用历史消息与旧图，避免私聊引用失效或错抓 last_private_images
            let q = self
                .resolve_quoted_message("", &scope, msg.reply_to_message_id.as_deref(), step_ts)
                .await;
            InboundContext {
                quoted_summary: q.summary,
                quoted_images: q.images,
                is_reply_to_bot: q.is_reply_to_bot,
                in_burst_cd: false,
                followup_prob: None,
                resolved_at_others: Vec::new(),
            }
        } else {
            InboundContext::default()
        }
    }

    async fn expand_and_reeval_pre_filter(
        &self,
        msg: &mut NormalizedMessage,
        now_ts: i64,
    ) -> Option<(bool, bool, bool)> {
        let was_pure_forward = msg.is_pure_forward
            || (msg.scene == Scene::Group
                && msg.text.trim().is_empty()
                && !msg.mention_bot
                && !msg.name_matched
                && msg.media.iter().any(|m| m.kind == MediaKind::Forward));
        self.expand_forward_messages(msg).await;
        if was_pure_forward {
            msg.is_pure_forward = true;
        }
        let FilterDecision::Allow {
            direct_trigger,
            eligible_for_random,
            eligible_for_followup,
        } = evaluate_pre_filter(msg, &self.cfg, now_ts)
        else {
            return None;
        };
        Some((
            direct_trigger,
            eligible_for_random && !msg.is_pure_forward,
            eligible_for_followup,
        ))
    }

    async fn register_inbound_or_redeliver(&self, msg: &NormalizedMessage, now_ts: i64) -> bool {
        match self.store.register_or_get_event(
            &msg.dedup_key,
            &msg.platform_message_id,
            &msg.raw_event_hash,
            msg.scene,
            msg.target_id(),
            &msg.sender_id,
            now_ts,
        ) {
            Ok(EventRegistration::Duplicate(existing)) => {
                if existing.model_called && !existing.qq_replied && existing.cached_reply_json.is_some()
                {
                    self.try_redeliver_cached_reply(msg, now_ts).await;
                    return false;
                }
                info!(
                    msg_id = %msg.platform_message_id,
                    prev_state = %existing.state,
                    "忽略重复投递的 OneBot 消息事件"
                );
                false
            }
            Ok(EventRegistration::New) => true,
            Err(err) => {
                error!(error = %err, "写入 SQLite 幂等账本失败，中止处理防止重复扣费");
                false
            }
        }
    }

    async fn try_redeliver_cached_reply(&self, msg: &NormalizedMessage, now_ts: i64) {
        let _inflight_guard = self.track_inflight_task();
        let session_lock = self.session_mutex(&msg.session_key());
        let _guard = session_lock.lock().await;
        let Ok(Some(latest)) = self.store.get_ledger_record(&msg.dedup_key) else {
            return;
        };
        if !latest.model_called || latest.qq_replied {
            return;
        }
        let Some(cached_json) = latest.cached_reply_json else {
            return;
        };
        let Ok(segments) = serde_json::from_str::<Vec<String>>(&cached_json) else {
            return;
        };
        if segments.is_empty() {
            return;
        }
        info!(
            msg_id = %msg.platform_message_id,
            segments = segments.len(),
            "持锁复检确认有未送达缓存回复，直接重发剩余分段（不重复调用模型）"
        );
        let fallback_trig = match msg.scene {
            Scene::Private => TriggerKind::PrivateChat,
            Scene::Group => TriggerKind::GroupMention,
        };
        let day_ts = if latest.created_ts > 0 {
            latest.created_ts
        } else {
            now_ts
        };
        let outcome = self
            .dispatch_segments(
                msg,
                Some(fallback_trig),
                false,
                false,
                &segments,
                None,
                None,
                &[],
                day_ts,
                now_ts,
            )
            .await;
        if matches!(
            outcome,
            super::dispatch::DispatchOutcome::Sent
                | super::dispatch::DispatchOutcome::SentInterruptedBySleep
        ) && msg.scene == Scene::Private
        {
            let scope = msg.session_key();
            let joined = segments.join("\n");
            let user_summary = build_media_label(&msg.text, &msg.media, false);
            let _ = self
                .store
                .append_private_exchange(&scope, &user_summary, &joined, now_ts);
            if self.cfg.enable_long_term_memory {
                let explicit_rem = super::heuristics::wants_explicit_remember(&msg.text);
                self.note_private_message_for_memory(
                    &scope,
                    &msg.sender_id,
                    &msg.sender_name,
                    explicit_rem,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn buffer_and_persist_group_msg(
        &self,
        gid: &str,
        msg: &NormalizedMessage,
        is_peer_bot: bool,
        is_reply_to_bot: bool,
        quoted_summary: Option<&str>,
        resolved_at_others: &[String],
        msg_images: &[MediaAttachment],
        has_voice_record: bool,
        step_ts: i64,
    ) {
        let base_label = build_media_label(&msg.text, msg_images, has_voice_record);
        let display_targets: Vec<String>;
        let marker_targets: &[String] = if msg.mention_bot && !resolved_at_others.is_empty() {
            display_targets = resolved_at_others
                .iter()
                .cloned()
                .chain(std::iter::once(self.cfg.bot_primary_name().to_string()))
                .collect();
            &display_targets
        } else {
            resolved_at_others
        };
        let buf_label = attach_thread_markers(&base_label, quoted_summary, marker_targets);
        if !buf_label.is_empty() {
            let db_id = self
                .store
                .append_group_recent_message(
                    gid,
                    &msg.platform_message_id,
                    &msg.sender_id,
                    &msg.sender_name,
                    msg.timestamp,
                    &buf_label,
                    false,
                    self.cfg.group_window_max.max(300),
                )
                .unwrap_or(0);
            let mentioned_self = msg.mention_bot || msg.name_matched || is_reply_to_bot;
            let social_ts = if msg.timestamp > 0 { msg.timestamp } else { step_ts };
            let _ = self
                .store
                .record_social_message(gid, &msg.sender_id, social_ts, mentioned_self);
            // 新群首条落库即锚定 window_start_id（episode_cursor_id = db_id - 1），防首次满裁前重启截断丢失早期消息
            if db_id > 0 {
                let _ = self
                    .store
                    .init_context_window_if_unset(&msg.session_key(), db_id, step_ts);
            }
            if let Some(trim_ev) = self.buffer.push(
                gid,
                BufferedGroupEntry {
                    db_id,
                    message_id: msg.platform_message_id.clone(),
                    sender_id: msg.sender_id.clone(),
                    sender_name: msg.sender_name.clone(),
                    timestamp: msg.timestamp,
                    content: buf_label,
                    images: msg_images.to_vec(),
                    images_consumed: false,
                    is_bot_self: false,
                },
            ) {
                self.handle_group_window_trim(gid, &trim_ev, step_ts);
            }
            if !is_peer_bot {
                self.buffer.record_human_activity(gid, step_ts);
            }
            // 仅真实人类消息计入蒸馏待处理计数（同行 Bot 仅作语境不空触发蒸馏），
            // 若用户本条是显式“记住”请求，跳过入站自动提炼，交由回复后的 explicit=true 专程提炼
            if !is_peer_bot && !super::heuristics::wants_explicit_remember(&msg.text) {
                self.note_group_message_for_memory(gid);
            }
        }
        let _ = self
            .store
            .update_state(&msg.dedup_key, "buffered", None, step_ts);
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_peer_bot_ingress(
        &self,
        msg: NormalizedMessage,
        in_burst_cd: bool,
        quoted_summary: Option<String>,
        quoted_images: Vec<MediaAttachment>,
        resolved_at_others: Vec<String>,
        msg_images: &[MediaAttachment],
        has_voice_record: bool,
        step_ts: i64,
    ) {
        let Some(gid) = msg.group_id.as_deref() else {
            let _ = self.store.update_state(
                &msg.dedup_key,
                "filtered",
                Some("peer_bot_non_mention_ignored"),
                step_ts,
            );
            return;
        };
        if self.jev.is_none() {
            let _ = self.store.update_state(
                &msg.dedup_key,
                "filtered",
                Some("peer_bot_non_mention_ignored"),
                step_ts,
            );
            return;
        }
        if in_burst_cd {
            let _ = self.store.update_state(
                &msg.dedup_key,
                "cooldown_blocked",
                Some("group_burst_cooldown"),
                step_ts,
            );
            return;
        }
        if let Err(reason) = self.buffer.can_chime_peer_bot(gid, step_ts, 300, 300) {
            let _ = self
                .store
                .update_state(&msg.dedup_key, "filtered", Some(reason), step_ts);
            return;
        }
        if msg.text.trim().chars().count() < 4 {
            let _ = self.store.update_state(
                &msg.dedup_key,
                "filtered",
                Some("peer_bot_low_content_skip"),
                step_ts,
            );
            return;
        }
        let first_line = build_media_label(&msg.text, msg_images, has_voice_record);
        let first_msg_id = msg.platform_message_id.clone();
        let entry = PendingJevEntry {
            latest_msg: msg,
            is_reply_to_bot: false,
            is_peer_bot: true,
            quoted_summary,
            quoted_images,
            resolved_at_others,
            merged_images: Vec::new(),
            has_voice_record: false,
            voice_msg_ids: Vec::new(),
            coalesced_lines: if first_line.is_empty() {
                Vec::new()
            } else {
                vec![first_line]
            },
            coalesced_msg_ids: if first_msg_id.is_empty() {
                Vec::new()
            } else {
                vec![first_msg_id]
            },
            eligible_for_random: true,
            eligible_for_followup: false,
        };
        self.evaluate_jev_and_dispatch(entry).await;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn queue_or_eval_pre_jev(
        &self,
        msg: NormalizedMessage,
        is_reply_to_bot: bool,
        quoted_summary: Option<String>,
        quoted_images: Vec<MediaAttachment>,
        resolved_at_others: Vec<String>,
        merged_images: Vec<MediaAttachment>,
        has_voice_record: bool,
        eligible_for_random: bool,
        eligible_for_followup: bool,
        pre_jev_ms: u64,
        step_ts: i64,
    ) {
        let first_line = build_media_label(&msg.text, &merged_images, has_voice_record);
        let first_msg_id = msg.platform_message_id.clone();
        let entry = PendingJevEntry {
            latest_msg: msg,
            is_reply_to_bot,
            is_peer_bot: false,
            quoted_summary,
            quoted_images,
            resolved_at_others,
            merged_images,
            has_voice_record,
            voice_msg_ids: if has_voice_record && !first_msg_id.is_empty() {
                vec![first_msg_id.clone()]
            } else {
                Vec::new()
            },
            coalesced_lines: (!first_line.is_empty())
                .then_some(first_line)
                .into_iter()
                .collect(),
            coalesced_msg_ids: (!first_msg_id.is_empty())
                .then_some(first_msg_id)
                .into_iter()
                .collect(),
            eligible_for_random,
            eligible_for_followup,
        };
        if pre_jev_ms == 0 {
            self.evaluate_jev_and_dispatch(entry).await;
        } else if let Some(old_dedup_key) = self.enqueue_or_merge_pending_jev(entry, pre_jev_ms) {
            let _ = self.store.update_state(
                &old_dedup_key,
                "coalesced",
                Some("merged_into_pre_jev_batch"),
                step_ts,
            );
        }
    }
}
