use super::{BridgeService, DispatchedBatch};
use crate::models::{NormalizedMessage, Scene, TriggerKind};
use crate::store::{ReserveOutcome, ReserveRequest, ReservedQuotaGuard};
use std::time::Instant;
use tracing::{error, info, warn};

impl BridgeService {
    pub(super) async fn execute_batch(&self, batch: DispatchedBatch) {
        if self.is_draining() {
            return;
        }
        let _inflight_guard = self.track_inflight_task();
        let msg = batch.latest_msg.clone();
        let trigger = batch.trigger;

        // 同会话严格串行执行 + 私聊/群聊独立并发信号量隔离（群聊长视频绝不饿死主人私聊！）
        let session_lock = self.session_mutex(&msg.session_key());
        let _session_guard = session_lock.lock().await;
        let sem = match msg.scene {
            Scene::Private => &self.private_sem,
            Scene::Group => &self.group_sem,
        };
        let Ok(_concurrency_permit) = sem.acquire().await else {
            return;
        };

        let start_ts = self.now_ts();
        if !self.recheck_group_trigger_in_lock(&msg, trigger, &batch, start_ts) {
            return;
        }

        let Some(mut effective_text) = self
            .build_effective_text_and_ptt(&msg, &batch, start_ts)
            .await
        else {
            return;
        };

        let Some((resolved_images, consumed_img_ids, had_direct_or_quoted_img)) = self
            .resolve_batch_images(&msg, trigger, &batch, &mut effective_text, start_ts)
            .await
        else {
            return;
        };
        let is_pure_photo_turn = effective_text.trim().is_empty() && !resolved_images.is_empty();
        // 先拿原始纯图空文案过 Google 晒图门禁，绝不把内部主脑回复指令泄漏成“群友附带文字”！
        let gate_caption = if is_pure_photo_turn {
            ""
        } else {
            effective_text.as_str()
        };

        let Some(photo_route_hint) = self
            .run_google_photo_gate_pre_quota(
                &msg,
                trigger,
                &batch,
                gate_caption,
                &resolved_images,
                start_ts,
            )
            .await
        else {
            return;
        };
        if is_pure_photo_turn {
            effective_text =
                "（对方发来了一张图片，随口回一句即可，不必描述画面）"
                    .to_string();
        } else if trigger == TriggerKind::GroupRandom
            && !resolved_images.is_empty()
            && photo_route_hint
                .as_ref()
                .and_then(|h| h.force_web_search)
                .unwrap_or(false)
        {
            // 晒图门禁已对附图举牌需要查证时，明确锚定优先核实附图，防止同人随后发出的无关短句把刚搜完的查证结果带跑偏
            effective_text = format!(
                "（请优先核实并回应附图里的核心新闻/截图内容；若下方附带文字与图片无关可忽略）：\n{effective_text}"
            );
        }

        let reserve_ts = self.now_ts();
        let Some(quota_guard) = self.reserve_dispatch_quota(&msg, trigger, &batch, reserve_ts)
        else {
            return;
        };

        // 在配额预占之后、紧邻 Layer 1 记忆装配处快照热窗上下文，确保 Layer 1 与 Layer 2 看到同一热窗边界
        let effective_group_ctx = msg.group_id.as_deref().map(|gid| {
            self.buffer.format_for_prompt_excluding(
                gid,
                self.cfg.group_window_max,
                &batch.coalesced_msg_ids,
            )
        });

        self.run_model_and_finalize(
            &msg,
            trigger,
            &batch,
            &effective_text,
            effective_group_ctx.as_deref(),
            &resolved_images,
            &consumed_img_ids,
            had_direct_or_quoted_img,
            is_pure_photo_turn,
            photo_route_hint,
            &quota_guard,
            reserve_ts,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_model_and_finalize(
        &self,
        msg: &NormalizedMessage,
        trigger: TriggerKind,
        batch: &DispatchedBatch,
        effective_text: &str,
        effective_group_ctx: Option<&str>,
        resolved_images: &[crate::media::ResolvedImage],
        consumed_img_ids: &[String],
        had_direct_or_quoted_img: bool,
        is_pure_photo_turn: bool,
        photo_route_hint: Option<crate::vcp::SemanticRouteHint>,
        quota_guard: &ReservedQuotaGuard,
        reserve_ts: i64,
    ) {
        let private_history = self.load_private_history_and_fold(msg, reserve_ts);
        let memory_split =
            self.recall_batch_memory(msg, batch, effective_text, &private_history, reserve_ts);
        let target_speaker_history = if is_pure_photo_turn {
            None
        } else {
            msg.group_id.as_deref().and_then(|gid| {
                self.buffer.recent_sender_lines(
                    gid,
                    &msg.sender_id,
                    reserve_ts,
                    90,
                    4,
                    &batch.coalesced_msg_ids,
                )
            })
        };
        let target_speaker_aliases =
            if msg.scene == Scene::Group && self.cfg.enable_long_term_memory {
                self.store
                    .get_profile_aliases(&msg.session_key(), &msg.sender_id)
                    .ok()
                    .flatten()
            } else {
                None
            };

        let recent_image_candidate = (resolved_images.is_empty() && !had_direct_or_quoted_img)
            .then(|| (trigger != TriggerKind::GroupRandom).then(|| self.find_recent_image_candidate(msg, reserve_ts)))
            .flatten()
            .flatten();
        let jev_intent = self
            .run_jev_intent_route(
                msg,
                trigger,
                batch,
                effective_text,
                effective_group_ctx,
                &private_history,
                resolved_images,
                photo_route_hint,
                recent_image_candidate.is_some(),
            )
            .await;
        let mut effective_text_owned = effective_text.to_string();
        let (recalled_images, recalled_consumed) = self
            .maybe_recall_jev_recent_images(
                msg,
                jev_intent.wants_recent_image,
                recent_image_candidate,
                &mut effective_text_owned,
            )
            .await;
        let final_images = if recalled_images.is_empty() { resolved_images } else { &recalled_images };
        let final_consumed = if recalled_consumed.is_empty() { consumed_img_ids } else { &recalled_consumed };
        let (relayed_video_notes, video_relay_usage) = self
            .resolve_batch_video_notes(msg, trigger, batch, &effective_text_owned, reserve_ts)
            .await;

        let started = Instant::now();
        let vcp_res = self
            .vcp
            .complete(
                msg,
                &effective_text_owned,
                final_images,
                trigger,
                effective_group_ctx,
                target_speaker_aliases.as_deref(),
                target_speaker_history.as_deref(),
                batch.quoted_summary.as_deref(),
                memory_split.static_prefix_block.as_deref(),
                memory_split.episodes_prefix_block.as_deref(),
                memory_split.dynamic_notes_block.as_deref(),
                relayed_video_notes.as_deref(),
                &private_history,
                jev_intent.route_hint.as_ref(),
            )
            .await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let done_ts = self.now_ts();

        let mut vcp_ok = match vcp_res {
            Ok(r) => r,
            Err(call_err) => {
                self.handle_vcp_failure(
                    msg,
                    trigger,
                    batch,
                    call_err,
                    video_relay_usage,
                    quota_guard,
                    elapsed_ms,
                    done_ts,
                )
                .await;
                return;
            }
        };
        if !video_relay_usage.is_empty() {
            vcp_ok.usage.add_assign(&video_relay_usage);
        }
        if self.drop_if_stale_random_reply(
            msg,
            trigger,
            batch.is_peer_bot,
            &batch.coalesced_msg_ids,
            &vcp_ok,
            quota_guard,
            reserve_ts,
            done_ts,
            elapsed_ms,
        ) {
            return;
        }
        self.handle_vcp_reply(
            msg,
            trigger,
            batch,
            &effective_text_owned,
            final_images,
            final_consumed,
            jev_intent.wants_voice,
            vcp_ok,
            quota_guard,
            elapsed_ms,
            done_ts,
        )
        .await;
    }

    fn recheck_group_trigger_in_lock(
        &self,
        msg: &NormalizedMessage,
        trigger: TriggerKind,
        batch: &DispatchedBatch,
        now_ts: i64,
    ) -> bool {
        if msg.scene != Scene::Group {
            return true;
        }
        let Some(gid) = msg.group_id.as_deref() else {
            return true;
        };
        if self
            .store
            .is_group_deep_sleeping(gid, now_ts)
            .unwrap_or(false)
        {
            info!(
                msg_id = %msg.platform_message_id,
                group_id = gid,
                "持锁后二次校验命中主人深睡暂停，拦截在途批次"
            );
            let _ = self.store.update_state(
                &msg.dedup_key,
                "filtered",
                Some("group_deep_sleep"),
                now_ts,
            );
            return false;
        }
        if batch.is_peer_bot && self.buffer.peer_bot_needs_human_break(gid) {
            info!(
                msg_id = %msg.platform_message_id,
                group_id = gid,
                trigger = trigger.as_str(),
                "同行 AI 连续对话间尚无人类插话，触发全路径防互刷断链锁"
            );
            let _ = self.store.update_state(
                &msg.dedup_key,
                "filtered",
                Some("peer_bot_anti_loop_break"),
                now_ts,
            );
            return false;
        }
        if trigger == TriggerKind::GroupRandom
            && self
                .buffer
                .sender_sent_at_other_since(gid, &msg.sender_id, msg.timestamp)
        {
            info!(
                msg_id = %msg.platform_message_id,
                group_id = gid,
                sender_id = %msg.sender_id,
                "同发信人紧接发出了 @他人/同行Bot 追问，持锁后静默避让防跨消息抢答"
            );
            let _ = self.store.update_state(
                &msg.dedup_key,
                "filtered",
                Some("sender_at_other_yield"),
                now_ts,
            );
            return false;
        }
        if trigger == TriggerKind::GroupRandom && batch.jev_approved {
            if batch.is_peer_bot {
                if let Err(reason) = self.buffer.can_chime_peer_bot(gid, now_ts, 300, 300) {
                    let _ = self
                        .store
                        .update_state(&msg.dedup_key, "filtered", Some(reason), now_ts);
                    return false;
                }
            } else if self.buffer.has_peer_bot_reply_since(
                gid,
                msg.timestamp,
                &self.cfg.peer_bot_qq,
                &batch.coalesced_msg_ids,
            ) {
                info!(
                    msg_id = %msg.platform_message_id,
                    "未点名随机冒泡前检测到同行 Bot 已抢先回复，直接让道防撞车科普"
                );
                let _ = self.store.update_state(
                    &msg.dedup_key,
                    "filtered",
                    Some("peer_bot_already_replied_yield"),
                    now_ts,
                );
                return false;
            }
            let in_hard_cd = self
                .buffer
                .secs_since_last_bot_reply(gid, now_ts)
                .map(|s| s < 90)
                .unwrap_or(false)
                || self.buffer.is_in_random_chime_cooldown(gid, now_ts, 90)
                || self.buffer.is_in_burst_cooldown(gid, now_ts);
            if in_hard_cd {
                let _ = self.store.update_state(
                    &msg.dedup_key,
                    "cooldown_blocked",
                    Some("random_chime_race_cooldown"),
                    now_ts,
                );
                return false;
            }
        } else if trigger == TriggerKind::GroupFollowUp {
            if batch.followup_was_active {
                if !self.buffer.is_followup_window_valid_for_sender(
                    gid,
                    &msg.sender_id,
                    now_ts,
                    self.cfg.group_followup_max_turns,
                ) {
                    let _ = self.store.update_state(
                        &msg.dedup_key,
                        "no_reply",
                        Some("followup_race_recheck_blocked"),
                        now_ts,
                    );
                    return false;
                }
            } else if self.buffer.is_in_burst_cooldown(gid, now_ts)
                || (!batch.jev_approved && self.buffer.is_peer_bot_yielding(gid, now_ts))
            {
                let _ = self.store.update_state(
                    &msg.dedup_key,
                    "no_reply",
                    Some("followup_cooldown_or_peer_yield"),
                    now_ts,
                );
                return false;
            }
        }
        true
    }

    fn reserve_dispatch_quota(
        &self,
        msg: &NormalizedMessage,
        trigger: TriggerKind,
        batch: &DispatchedBatch,
        reserve_ts: i64,
    ) -> Option<ReservedQuotaGuard> {
        let user_cd = match msg.scene {
            Scene::Private => self.cfg.private_cooldown_seconds,
            Scene::Group => {
                if batch.is_peer_bot {
                    180
                } else if trigger == TriggerKind::GroupFollowUp
                    || batch.is_reply_to_bot
                    || batch.followup_was_active
                {
                    self.cfg.group_followup_cooldown_seconds
                } else {
                    self.cfg.user_cooldown_seconds
                }
            }
        };
        let effective_random_limit = if self.cfg.enable_dynamic_sleep {
            0
        } else {
            self.cfg.random_reply_daily_limit
        };

        match self.store.check_and_reserve_dispatch(ReserveRequest {
            dedup_key: &msg.dedup_key,
            scene: msg.scene,
            trigger,
            target_id: msg.target_id(),
            sender_id: &msg.sender_id,
            now_ts: reserve_ts,
            user_cooldown_secs: user_cd,
            group_random_cooldown_secs: self.cfg.random_reply_cooldown_seconds,
            group_random_daily_limit: effective_random_limit,
            sleep_policy: if self.cfg.enable_dynamic_sleep {
                Some(self.sleep_policy())
            } else {
                None
            },
            private_daily_limit: self.cfg.private_daily_limit,
            group_daily_limit: self.cfg.group_daily_limit,
            group_random_soft_stop_calls: self.cfg.group_random_soft_stop_calls,
            global_daily_limit: self.cfg.model_call_daily_limit,
        }) {
            Ok(ReserveOutcome::Reserved(guard)) => Some(guard),
            Ok(ReserveOutcome::CooldownBlocked(reason)) => {
                info!(
                    msg_id = %msg.platform_message_id,
                    scene = msg.scene.as_str(),
                    trigger = trigger.as_str(),
                    reason = reason,
                    "触发冷却限制，本次不调用模型"
                );
                None
            }
            Ok(ReserveOutcome::QuotaBlocked(reason)) => {
                warn!(
                    msg_id = %msg.platform_message_id,
                    scene = msg.scene.as_str(),
                    trigger = trigger.as_str(),
                    reason = reason,
                    "达到每日调用上限或体力槽耗尽，仅缓存不调用模型"
                );
                None
            }
            Err(err) => {
                error!(error = %err, "预占调用配额失败");
                None
            }
        }
    }

    async fn build_effective_text_and_ptt(
        &self,
        msg: &NormalizedMessage,
        batch: &DispatchedBatch,
        reserve_ts: i64,
    ) -> Option<String> {
        let non_placeholder_lines: Vec<&str> = batch
            .coalesced_lines
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|l| !super::heuristics::is_media_placeholder_line(l))
            .collect();
        let single_base_text = if !msg.text.trim().is_empty() {
            msg.text.trim()
        } else if non_placeholder_lines.len() == 1 {
            // 先发文字问题、后补纯图/纯语音时，保留批次中唯一的有效文字（防止被末条空文本覆盖丢失原问题）
            non_placeholder_lines[0]
        } else {
            ""
        };
        let mut effective_text = if non_placeholder_lines.len() > 1 {
            if msg.scene == Scene::Private {
                // 私聊连发直接换行拼接，绝不塞“该群友...挑最核心的一点回”污染私聊回复与 private_turns
                non_placeholder_lines.join("\n")
            } else {
                format!(
                    "（该群友刚刚连续敲出的几句补充，请合并为同一人的完整意思回应，挑最核心的一点回即可）：\n{}",
                    non_placeholder_lines.join("\n")
                )
            }
        } else if non_placeholder_lines.is_empty() && batch.coalesced_lines.len() > 1 {
            // 连发多张纯图/纯语音时保持空文本，既不向晒图门禁泄漏包装语，也不架空拉图/转写失败拦截
            String::new()
        } else if !msg.mentioned_targets.is_empty() {
            let at_names: Vec<String> = msg
                .mentioned_targets
                .iter()
                .map(|raw_t| {
                    let resolved = msg
                        .group_id
                        .as_deref()
                        .map(|gid| self.buffer.resolve_qq_name(gid, raw_t))
                        .unwrap_or_else(|| raw_t.clone());
                    format!("@{resolved}")
                })
                .collect();
            if single_base_text.is_empty() {
                format!("[对 {} 说]", at_names.join(" "))
            } else if msg.mention_bot {
                // 句中已原位保留 @称呼 时，不再在句首误贴 [对 @... 说]
                single_base_text.to_string()
            } else {
                format!("[对 {} 说] {single_base_text}", at_names.join(" "))
            }
        } else if !single_base_text.is_empty() {
            single_base_text.to_string()
        } else {
            msg.text.clone()
        };

        if batch.has_voice_record {
            let already_transcribed_any = msg.text.starts_with("（语音消息）：")
                || batch
                    .coalesced_lines
                    .iter()
                    .any(|l| l.starts_with("（语音消息）："));
            let voice_ids: Vec<String> = if !batch.voice_msg_ids.is_empty() {
                batch
                    .voice_msg_ids
                    .iter()
                    .filter(|id| {
                        !(msg.text.starts_with("（语音消息）：") && *id == &msg.platform_message_id)
                    })
                    .cloned()
                    .collect()
            } else if !already_transcribed_any && !msg.platform_message_id.is_empty() {
                vec![msg.platform_message_id.clone()]
            } else {
                Vec::new()
            };
            let mut transcribed_parts: Vec<String> = Vec::new();
            for vid in &voice_ids {
                match self.ws_hub.fetch_ptt_text(vid, self.ws_ack_timeout).await {
                    Ok(Some(ptt_txt)) => {
                        info!(msg_id = %vid, chars = ptt_txt.chars().count(), "成功通过 NapCat 转写 QQ 语音消息");
                        transcribed_parts.push(ptt_txt);
                    }
                    Ok(None) | Err(_) => warn!(msg_id = %vid, "QQ 语音转文字为空或失败"),
                }
            }
            if !transcribed_parts.is_empty() {
                let joined_ptt = transcribed_parts.join(" ");
                if effective_text.is_empty() {
                    effective_text = format!("（语音消息）：{joined_ptt}");
                } else {
                    effective_text = format!("{effective_text}\n（附带语音）：{joined_ptt}");
                }
            } else if !voice_ids.is_empty()
                && effective_text.is_empty()
                && batch.merged_images.is_empty()
            {
                let _ = self.store.mark_pre_model_failed(
                    &msg.dedup_key,
                    "ptt_transcribe_failed",
                    reserve_ts,
                );
                return None;
            }
        }
        Some(effective_text)
    }
}
