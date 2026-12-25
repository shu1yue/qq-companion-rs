use super::debounce::PendingJevEntry;
use super::heuristics::{build_media_label, extract_leading_text_at_target, is_meta_debug_chatter};
use super::{BridgeService, DispatchedBatch};
use crate::models::{MediaAttachment, NormalizedMessage, Scene, TriggerKind};

impl BridgeService {
    pub(super) fn handle_explicit_at_other_or_meta_guard(
        &self,
        msg: &NormalizedMessage,
        is_reply_to_bot: bool,
        step_ts: i64,
    ) -> bool {
        if msg.scene != Scene::Group {
            return false;
        }
        if !msg.mentioned_targets.is_empty() || !msg.mentioned_qqs.is_empty() {
            let at_peer_bot = msg
                .mentioned_qqs
                .iter()
                .any(|qq| self.cfg.peer_bot_qq.contains(qq))
                || msg.mentioned_targets.iter().any(|t| {
                    t.strip_prefix("QQ:")
                        .map(|qq| self.cfg.peer_bot_qq.contains(qq))
                        .unwrap_or(false)
                });
            if at_peer_bot && !msg.mention_bot {
                if let Some(gid) = msg.group_id.as_deref() {
                    self.buffer.mark_peer_bot_activity(gid, step_ts, 12);
                }
            }
            if !msg.mention_bot && !msg.name_matched && (!is_reply_to_bot || at_peer_bot) {
                if let Some(gid) = msg.group_id.as_deref() {
                    self.buffer
                        .mark_sender_at_other(gid, &msg.sender_id, msg.timestamp.max(step_ts));
                }
                self.withdraw_pending_jev_for_other_at(msg, step_ts);
                let reason = if is_reply_to_bot && at_peer_bot {
                    "reply_to_bot_but_at_peer_bot"
                } else {
                    "explicit_at_other_user"
                };
                let _ = self
                    .store
                    .update_state(&msg.dedup_key, "filtered", Some(reason), step_ts);
                return true;
            }
        }

        if !msg.mention_bot && !msg.name_matched && !is_reply_to_bot {
            if let Some(target_token) = extract_leading_text_at_target(&msg.text) {
                let lower = target_token.to_ascii_lowercase();
                let is_all = matches!(lower.as_str(), "all" | "everyone")
                    || target_token.starts_with("全体成员")
                    || target_token == "全体";
                let is_self_alias = self
                    .cfg
                    .bot_aliases
                    .iter()
                    .any(|a| !a.is_empty() && a.eq_ignore_ascii_case(target_token));
                if !is_all && !is_self_alias {
                    if let Some(gid) = msg.group_id.as_deref() {
                        self.buffer.mark_sender_at_other(
                            gid,
                            &msg.sender_id,
                            msg.timestamp.max(step_ts),
                        );
                        self.mark_peer_yield_if_text_at_peer(gid, msg, target_token, step_ts);
                    }
                    self.withdraw_pending_jev_for_other_at(msg, step_ts);
                    let _ = self.store.update_state(
                        &msg.dedup_key,
                        "filtered",
                        Some("explicit_text_at_other_user"),
                        step_ts,
                    );
                    return true;
                }
            }
            self.maybe_withdraw_photo_for_plain_peer_call(msg, step_ts);
        }

        if !msg.mention_bot && !is_reply_to_bot && msg.name_matched && is_meta_debug_chatter(&msg.text)
        {
            let _ = self.store.update_state(
                &msg.dedup_key,
                "filtered",
                Some("meta_debug_chatter_ignored"),
                step_ts,
            );
            return true;
        }
        false
    }

    fn withdraw_pending_jev_for_other_at(&self, msg: &NormalizedMessage, step_ts: i64) {
        if let Some(prev) = self.drain_pending_jev_for_sender(msg) {
            let _ = self.store.update_state(
                &prev.latest_msg.dedup_key,
                "filtered",
                Some("withdrawn_by_at_other_user"),
                step_ts,
            );
        }
        if let Some(prev) = self.drain_pending_random_photo_batch_for_sender(msg) {
            let _ = self.store.update_state(
                &prev.latest_msg.dedup_key,
                "filtered",
                Some("withdrawn_by_at_other_user"),
                step_ts,
            );
        }
    }

    fn mark_peer_yield_if_text_at_peer(
        &self,
        gid: &str,
        msg: &NormalizedMessage,
        target_token: &str,
        step_ts: i64,
    ) {
        let peer_resolved_names: Vec<String> = self
            .cfg
            .peer_bot_qq
            .iter()
            .map(|qq| self.buffer.resolve_qq_name(gid, &format!("QQ:{qq}")))
            .filter(|n| !n.is_empty() && !n.starts_with("QQ:"))
            .collect();
        let matched_peer_direct = self.cfg.peer_bot_qq.iter().any(|qq| {
            let resolved = self.buffer.resolve_qq_name(gid, &format!("QQ:{qq}"));
            (!resolved.is_empty() && resolved.eq_ignore_ascii_case(target_token))
                || qq.eq_ignore_ascii_case(target_token)
        });
        let matched_peer_memory_alias = !matched_peer_direct
            && self.cfg.enable_long_term_memory
            && self
                .store
                .search_scope_slang_notes(&msg.session_key(), target_token, 2)
                .ok()
                .map(|notes| {
                    notes.iter().any(|n| {
                        let c = n.content.to_lowercase();
                        peer_resolved_names
                            .iter()
                            .any(|pn| c.contains(&pn.to_lowercase()))
                            || self.cfg.peer_bot_qq.iter().any(|qq| c.contains(qq))
                    })
                })
                .unwrap_or(false);
        if matched_peer_direct || matched_peer_memory_alias {
            self.buffer.mark_peer_bot_activity(gid, step_ts, 12);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_or_queue_trigger(
        &self,
        msg: NormalizedMessage,
        direct_trigger: bool,
        eligible_for_random: bool,
        eligible_for_followup: bool,
        is_peer_bot: bool,
        is_reply_to_bot: bool,
        in_burst_cd: bool,
        followup_prob: Option<f64>,
        quoted_summary: Option<String>,
        quoted_images: Vec<MediaAttachment>,
        resolved_at_others: Vec<String>,
        msg_image_attachments: Vec<MediaAttachment>,
        has_voice_record: bool,
        has_video_attachment: bool,
        step_ts: i64,
    ) {
        let debounce_ms = match msg.scene {
            Scene::Private => self.cfg.private_debounce_ms,
            Scene::Group => self.cfg.group_debounce_ms,
        };
        if self.try_coalesce_inbound_queues(
            &msg,
            is_peer_bot,
            is_reply_to_bot,
            eligible_for_random,
            eligible_for_followup,
            quoted_summary.as_ref(),
            &quoted_images,
            &resolved_at_others,
            &msg_image_attachments,
            has_voice_record,
            debounce_ms,
            step_ts,
        ) {
            return;
        }

        let direct_mention_bypass_jev = msg.mention_bot
            || is_reply_to_bot
            || (msg.name_matched && self.jev.is_none());
        let drained_pre_jev = if msg.scene == Scene::Group && direct_mention_bypass_jev {
            self.drain_pending_jev_for_sender(&msg)
        } else {
            None
        };
        let followup_was_active = followup_prob.is_some();

        let Some(trigger) = self
            .resolve_trigger_or_queue_jev(
                &msg,
                direct_trigger,
                direct_mention_bypass_jev,
                eligible_for_random,
                eligible_for_followup,
                is_reply_to_bot,
                in_burst_cd,
                followup_prob,
                followup_was_active,
                quoted_summary.clone(),
                quoted_images.clone(),
                resolved_at_others,
                msg_image_attachments.clone(),
                has_voice_record,
                has_video_attachment,
                debounce_ms,
                step_ts,
            )
            .await
        else {
            return;
        };

        self.build_and_enqueue_batch(
            msg,
            trigger,
            is_peer_bot,
            is_reply_to_bot,
            followup_was_active,
            quoted_summary,
            quoted_images,
            msg_image_attachments,
            has_voice_record,
            drained_pre_jev,
            debounce_ms,
            step_ts,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    fn try_coalesce_inbound_queues(
        &self,
        msg: &NormalizedMessage,
        is_peer_bot: bool,
        is_reply_to_bot: bool,
        eligible_for_random: bool,
        eligible_for_followup: bool,
        quoted_summary: Option<&String>,
        quoted_images: &[MediaAttachment],
        resolved_at_others: &[String],
        msg_images: &[MediaAttachment],
        has_voice_record: bool,
        debounce_ms: u64,
        step_ts: i64,
    ) -> bool {
        if debounce_ms > 0 && !is_peer_bot {
            if let Some(old_dedup_key) = self.try_coalesce_into_pending(
                msg,
                is_reply_to_bot,
                quoted_summary.cloned(),
                quoted_images,
                msg_images,
                has_voice_record,
                debounce_ms,
            ) {
                let _ = self.store.update_state(
                    &old_dedup_key,
                    "coalesced",
                    Some("merged_into_same_sender_batch"),
                    step_ts,
                );
                return true;
            }
        }
        if msg.scene == Scene::Group
            && debounce_ms > 0
            && !is_peer_bot
            && !msg.mention_bot
            && !is_reply_to_bot
            && self.jev.is_some()
        {
            let (cand_random, cand_followup) = if msg.name_matched {
                (true, true)
            } else {
                (eligible_for_random, eligible_for_followup)
            };
            let pre_jev_ms = if msg.name_matched {
                debounce_ms.clamp(150, 2500)
            } else {
                debounce_ms.clamp(150, 3500)
            };
            if let Some(old_dedup_key) = self.try_coalesce_into_pending_jev(
                msg,
                is_reply_to_bot,
                quoted_summary.cloned(),
                quoted_images,
                resolved_at_others,
                msg_images,
                has_voice_record,
                cand_random,
                cand_followup,
                pre_jev_ms,
            ) {
                let _ = self.store.update_state(
                    &old_dedup_key,
                    "coalesced",
                    Some("merged_into_pre_jev_batch"),
                    step_ts,
                );
                return true;
            }
        }
        if msg.scene == Scene::Group
            && debounce_ms > 0
            && !msg.mention_bot
            && !msg.name_matched
            && !is_reply_to_bot
            && self.has_pending_batch_for_session(&msg.session_key())
        {
            let _ = self.store.update_state(
                &msg.dedup_key,
                "filtered",
                Some("another_speaker_debounce_in_flight"),
                step_ts,
            );
            return true;
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    async fn resolve_trigger_or_queue_jev(
        &self,
        msg: &NormalizedMessage,
        direct_trigger: bool,
        direct_mention_bypass_jev: bool,
        eligible_for_random: bool,
        eligible_for_followup: bool,
        is_reply_to_bot: bool,
        in_burst_cd: bool,
        followup_prob: Option<f64>,
        followup_was_active: bool,
        quoted_summary: Option<String>,
        quoted_images: Vec<MediaAttachment>,
        resolved_at_others: Vec<String>,
        msg_images: Vec<MediaAttachment>,
        has_voice_record: bool,
        has_video_attachment: bool,
        debounce_ms: u64,
        step_ts: i64,
    ) -> Option<TriggerKind> {
        if msg.scene == Scene::Private {
            return Some(TriggerKind::PrivateChat);
        }
        let is_mention_only = msg
            .group_id
            .as_deref()
            .is_some_and(|gid| self.cfg.mention_only_group_ids.contains(gid));
        if direct_trigger {
            if direct_mention_bypass_jev {
                return Some(TriggerKind::GroupMention);
            }
            let pre_jev_ms = if debounce_ms == 0 {
                0
            } else {
                debounce_ms.clamp(150, 2500)
            };
            self.queue_or_eval_pre_jev(
                msg.clone(),
                is_reply_to_bot,
                quoted_summary,
                quoted_images,
                resolved_at_others,
                msg_images,
                has_voice_record,
                !is_mention_only,
                !is_mention_only,
                pre_jev_ms,
                step_ts,
            )
            .await;
            return None;
        }
        if is_reply_to_bot
            && (!msg.text.trim().is_empty()
                || !msg_images.is_empty()
                || has_voice_record
                || has_video_attachment)
        {
            let _ = self.store.update_state(
                &msg.dedup_key,
                "reply_to_bot_triggered",
                None,
                step_ts,
            );
            return Some(TriggerKind::GroupMention);
        }
        if is_mention_only {
            let _ = self.store.update_state(
                &msg.dedup_key,
                "filtered",
                Some("mention_only_group_skip"),
                step_ts,
            );
            return None;
        }
        if in_burst_cd {
            let _ = self.store.update_state(
                &msg.dedup_key,
                "cooldown_blocked",
                Some("group_burst_cooldown"),
                step_ts,
            );
            return None;
        }
        if self.jev.is_some() {
            let is_ds_group = crate::vcp::is_dashscope_backend(
                &self.cfg.vcp_group_base_url,
                &self.cfg.vcp_group_agent,
            );
            let has_dedicated_casual = !self.cfg.vcp_group_casual_agent.trim().is_empty()
                && self.cfg.vcp_group_casual_agent != self.cfg.vcp_group_agent;
            let can_screen_photo = self.jev.as_ref().is_some_and(|j| j.supports_multimodal())
                || (is_ds_group && !self.cfg.vcp_vision_agent.trim().is_empty())
                || (!is_ds_group && has_dedicated_casual);
            let has_real_photo = !msg.is_pure_forward
                && can_screen_photo
                && self.cfg.enable_image
                && msg_images.iter().any(|m| !m.is_sticker);
            let worth_jev_queue = eligible_for_random
                || (followup_was_active && eligible_for_followup && !msg.is_pure_forward)
                || has_real_photo;
            if !worth_jev_queue {
                let _ = self.store.update_state(
                    &msg.dedup_key, "filtered", Some("low_content_or_media_skip"), step_ts,
                );
                return None;
            }
            let pre_jev_ms = if debounce_ms == 0 {
                0
            } else if has_real_photo && msg.text.trim().is_empty() {
                debounce_ms.clamp(150, 5500)
            } else {
                debounce_ms.clamp(150, 3500)
            };
            self.queue_or_eval_pre_jev(
                msg.clone(), is_reply_to_bot, quoted_summary, quoted_images, resolved_at_others,
                msg_images, has_voice_record, eligible_for_random, eligible_for_followup,
                pre_jev_ms, step_ts,
            ).await;
            return None;
        }
        if msg
            .group_id
            .as_deref()
            .is_some_and(|gid| self.buffer.is_peer_bot_yielding(gid, step_ts))
        {
            let _ = self.store.update_state(
                &msg.dedup_key,
                "filtered",
                Some("peer_bot_conversation_yield"),
                step_ts,
            );
            return None;
        }
        let effective_followup = eligible_for_followup && !msg.is_pure_forward;
        if (followup_was_active && !effective_followup)
            || (!followup_was_active && !eligible_for_random)
        {
            let _ = self.store.update_state(
                &msg.dedup_key,
                "filtered",
                Some("low_content_or_media_skip"),
                step_ts,
            );
            return None;
        }
        self.fallback_ordinary_trigger(
            msg,
            eligible_for_random,
            effective_followup,
            followup_prob,
            step_ts,
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_and_enqueue_batch(
        &self,
        mut msg: NormalizedMessage,
        trigger: TriggerKind,
        is_peer_bot: bool,
        mut is_reply_to_bot: bool,
        followup_was_active: bool,
        mut quoted_summary: Option<String>,
        mut quoted_images: Vec<MediaAttachment>,
        msg_image_attachments: Vec<MediaAttachment>,
        has_voice_record: bool,
        drained_pre_jev: Option<PendingJevEntry>,
        debounce_ms: u64,
        step_ts: i64,
    ) {
        let first_line = build_media_label(&msg.text, &msg_image_attachments, has_voice_record);
        let first_msg_id = msg.platform_message_id.clone();
        let mut coalesced_lines = Vec::new();
        let mut coalesced_msg_ids = Vec::new();
        let mut merged_images = Vec::new();
        let mut voice_msg_ids = Vec::new();
        let mut combined_voice = has_voice_record;
        if let Some(prev) = drained_pre_jev {
            let _ = self.store.update_state(
                &prev.latest_msg.dedup_key,
                "coalesced",
                Some("merged_into_explicit_mention_batch"),
                step_ts,
            );
            msg.mention_bot |= prev.latest_msg.mention_bot;
            msg.name_matched |= prev.latest_msg.name_matched;
            msg.reply_to_message |= prev.latest_msg.reply_to_message;
            if msg.reply_to_message_id.is_none() {
                msg.reply_to_message_id = prev.latest_msg.reply_to_message_id;
            }
            is_reply_to_bot |= prev.is_reply_to_bot;
            if quoted_summary.is_none() {
                quoted_summary = prev.quoted_summary;
            }
            if quoted_images.is_empty() {
                quoted_images = prev.quoted_images;
            }
            coalesced_lines.extend(prev.coalesced_lines);
            coalesced_msg_ids.extend(prev.coalesced_msg_ids);
            merged_images.extend(prev.merged_images);
            voice_msg_ids.extend(prev.voice_msg_ids);
            combined_voice |= prev.has_voice_record;
        }
        if !first_line.is_empty() {
            coalesced_lines.push(first_line);
        }
        if !first_msg_id.is_empty() {
            if !coalesced_msg_ids.iter().any(|x| x == &first_msg_id) {
                coalesced_msg_ids.push(first_msg_id.clone());
            }
            if has_voice_record
                && !msg.text.starts_with("（语音消息）：")
                && !voice_msg_ids.iter().any(|x| x == &first_msg_id)
            {
                voice_msg_ids.push(first_msg_id);
            }
        }
        merged_images.extend(msg_image_attachments);

        let effective_debounce_ms =
            if msg.scene == Scene::Group && (msg.mention_bot || is_reply_to_bot) {
                debounce_ms.min(2000)
            } else {
                debounce_ms
            };
        let batch = DispatchedBatch {
            latest_msg: msg,
            trigger,
            jev_approved: false,
            jev_prob_to_bot: None,
            jev_value_risk: false,
            jev_hidden_meme: false,
            followup_is_bystander: false,
            is_reply_to_bot,
            is_peer_bot,
            followup_was_active,
            quoted_summary,
            quoted_images,
            merged_images,
            has_voice_record: combined_voice,
            voice_msg_ids,
            coalesced_lines,
            coalesced_msg_ids,
        };
        if effective_debounce_ms == 0 {
            self.execute_batch(batch).await;
        } else if let Some(old_dedup_key) = self.enqueue_or_merge_batch(batch, effective_debounce_ms)
        {
            let _ = self.store.update_state(
                &old_dedup_key,
                "coalesced",
                Some("merged_into_same_sender_batch"),
                step_ts,
            );
        }
    }
}
