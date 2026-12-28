use super::debounce::PendingJevEntry;
use super::heuristics::{attach_thread_markers, build_media_label};
use super::memory_guard::is_peer_bot_focused_text;
use super::{BridgeService, DispatchedBatch};
use crate::jev::JevVerdict;
use crate::models::{NormalizedMessage, TriggerKind};
use rand::Rng;
use tracing::{error, info, warn};

const JEV_CONTEXT_TAIL_LINES: usize = 16;

struct AirGateContext {
    in_hard_chime_cd: bool,
    in_light_sleep: bool,
    in_peer_bot_yield: bool,
    recent_reply_penalty: f64,
    followup_prob: Option<f64>,
    followup_partner: Option<String>,
    followup_is_mention_win: bool,
    followup_was_active: bool,
    followup_generation: u64,
}

impl BridgeService {
    /// 6 维独立 Jev Rubric 读空气裁判（注入近期自身发言与阶段胶囊，绝不丢弃显式叫名）。
    pub(super) async fn evaluate_jev_and_dispatch(&self, entry: PendingJevEntry) {
        let step_ts = self.now_ts();
        let Some(gid) = entry.latest_msg.group_id.clone() else {
            return;
        };
        if !self.check_air_gate_preconditions(&gid, &entry.latest_msg, step_ts) {
            return;
        }
        let ctx = self.collect_air_gate_context(&gid, step_ts);

        let has_non_placeholder_text = !entry.latest_msg.text.trim().is_empty()
            || entry
                .coalesced_lines
                .iter()
                .any(|l| !super::heuristics::is_media_placeholder_line(l));
        let is_pure_photo_only = !entry.latest_msg.is_pure_forward
            && self.cfg.enable_image
            && entry.merged_images.iter().any(|m| !m.is_sticker)
            && !entry.has_voice_record
            && !has_non_placeholder_text;
        if !ctx.followup_was_active
            && !entry.latest_msg.name_matched
            && !entry.is_peer_bot
            && (!entry.eligible_for_random || is_pure_photo_only)
        {
            self.handle_pure_photo_shortcut(&gid, entry, &ctx, step_ts)
                .await;
            return;
        }
        if ctx.in_light_sleep && entry.is_peer_bot {
            let _ = self.store.update_state(
                &entry.latest_msg.dedup_key,
                "filtered",
                Some("group_light_sleep_skip"),
                step_ts,
            );
            return;
        }
        self.run_jev_air_and_dispatch(&gid, entry, &ctx, step_ts)
            .await;
    }

    fn check_air_gate_preconditions(
        &self,
        gid: &str,
        msg: &NormalizedMessage,
        step_ts: i64,
    ) -> bool {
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
            return false;
        }
        // 口头点名（name_matched）绝不被突发冷却/旁人防抖/在途锁秒杀，照常交 Jev 研判
        if !msg.name_matched {
            if self.buffer.is_in_burst_cooldown(gid, step_ts) {
                let _ = self.store.update_state(
                    &msg.dedup_key,
                    "cooldown_blocked",
                    Some("group_burst_cooldown"),
                    step_ts,
                );
                return false;
            }
            if self.has_pending_batch_for_session(&msg.session_key()) {
                let _ = self.store.update_state(
                    &msg.dedup_key,
                    "filtered",
                    Some("another_speaker_debounce_in_flight"),
                    step_ts,
                );
                return false;
            }
            if self.session_mutex(&msg.session_key()).try_lock().is_err() {
                let _ = self.store.update_state(
                    &msg.dedup_key,
                    "filtered",
                    Some("group_reply_in_flight"),
                    step_ts,
                );
                return false;
            }
        }
        true
    }

    fn collect_air_gate_context(&self, gid: &str, step_ts: i64) -> AirGateContext {
        let secs_since_reply = self.buffer.secs_since_last_bot_reply(gid, step_ts);
        let in_light_sleep = self.cfg.enable_dynamic_sleep
            && self
                .store
                .is_group_light_sleeping(gid, step_ts)
                .unwrap_or(false);
        let effective_soft_stop = self
            .store
            .effective_group_random_soft_stop_calls(self.cfg.group_random_soft_stop_calls, step_ts);
        let in_random_soft_stop = effective_soft_stop > 0
            && self.store.today_group_model_calls(step_ts) >= effective_soft_stop;
        let in_hard_chime_cd = secs_since_reply.map(|s| s < 90).unwrap_or(false)
            || self.buffer.is_in_random_chime_cooldown(gid, step_ts, 90)
            || in_light_sleep
            || in_random_soft_stop;
        let in_peer_bot_yield = self.buffer.is_peer_bot_yielding(gid, step_ts);
        let recent_reply_penalty = match secs_since_reply {
            Some(s) if (90..=240).contains(&s) => 0.10,
            _ => 0.0,
        };
        let followup_prob =
            self.buffer
                .current_followup_prob(gid, step_ts, &self.cfg.group_followup_probs);
        AirGateContext {
            in_hard_chime_cd,
            in_light_sleep,
            in_peer_bot_yield,
            recent_reply_penalty,
            followup_was_active: followup_prob.is_some(),
            followup_prob,
            followup_partner: self.buffer.followup_partner_id(gid, step_ts),
            followup_is_mention_win: self.buffer.followup_opened_by_mention(gid, step_ts),
            followup_generation: self.buffer.followup_generation(gid),
        }
    }

    async fn handle_pure_photo_shortcut(
        &self,
        gid: &str,
        entry: PendingJevEntry,
        ctx: &AirGateContext,
        step_ts: i64,
    ) {
        let msg = entry.latest_msg;
        let is_ds_group = crate::vcp::is_dashscope_backend(
            &self.cfg.vcp_group_base_url,
            &self.cfg.vcp_group_agent,
        );
        let has_dedicated_casual = !self.cfg.vcp_group_casual_agent.trim().is_empty()
            && self.cfg.vcp_group_casual_agent != self.cfg.vcp_group_agent;
        let can_screen_photo = self
            .jev
            .as_ref()
            .is_some_and(|j| j.supports_multimodal())
            || (is_ds_group && !self.cfg.vcp_vision_agent.trim().is_empty())
            || (!is_ds_group && has_dedicated_casual);
        let has_real_photo = !msg.is_pure_forward
            && can_screen_photo
            && self.cfg.enable_image
            && entry.merged_images.iter().any(|m| !m.is_sticker);
        let in_photo_scan_cd = self.buffer.is_in_photo_scan_cooldown(gid, step_ts, 30);
        if has_real_photo && !ctx.in_hard_chime_cd && !in_photo_scan_cd && !ctx.in_peer_bot_yield {
            self.buffer.mark_photo_scan(gid, step_ts);
            let gate_mode = if self.jev.as_ref().is_some_and(|j| j.supports_multimodal()) {
                "Google多模态门禁"
            } else {
                "视觉Flash初筛"
            };
            info!(
                msg_id = %msg.platform_message_id,
                gate_mode = gate_mode,
                "群友晒出真实截图/照片，进入低成本晒图门禁判断是否接梗"
            );
            let _ = self.store.update_state(
                &msg.dedup_key,
                "jev_real_photo_semantic_scan",
                None,
                step_ts,
            );
            let batch = DispatchedBatch {
                latest_msg: msg,
                trigger: TriggerKind::GroupRandom,
                jev_approved: true,
                jev_prob_to_bot: Some(0.0),
                jev_value_risk: false,
                jev_hidden_meme: false,
                followup_is_bystander: false,
                is_reply_to_bot: entry.is_reply_to_bot,
                is_peer_bot: false,
                followup_was_active: false,
                quoted_summary: entry.quoted_summary,
                quoted_images: entry.quoted_images,
                merged_images: entry.merged_images,
                has_voice_record: entry.has_voice_record,
                voice_msg_ids: entry.voice_msg_ids,
                coalesced_lines: entry.coalesced_lines,
                coalesced_msg_ids: entry.coalesced_msg_ids,
            };
            self.execute_batch(batch).await;
        } else {
            let reason = if has_real_photo && (ctx.in_hard_chime_cd || in_photo_scan_cd) {
                "real_photo_cooldown_skip"
            } else {
                "low_content_or_media_skip"
            };
            let _ = self
                .store
                .update_state(&msg.dedup_key, "filtered", Some(reason), step_ts);
        }
    }

    async fn run_jev_air_and_dispatch(
        &self,
        gid: &str,
        entry: PendingJevEntry,
        ctx: &AirGateContext,
        step_ts: i64,
    ) {
        let Some(jev_client) = self.jev.as_ref() else {
            return;
        };
        let msg = entry.latest_msg;
        let jev_ctx_tail = self.buffer.format_for_prompt_excluding(
            gid,
            JEV_CONTEXT_TAIL_LINES,
            &entry.coalesced_msg_ids,
        );
        let jev_bot_memory = self.build_jev_recent_memory_snippet(gid, step_ts);
        let combined_eval_base = if entry.coalesced_lines.is_empty() {
            build_media_label(&msg.text, &entry.merged_images, entry.has_voice_record)
        } else {
            entry.coalesced_lines.join(" / ")
        };
        let eval_text = attach_thread_markers(
            &combined_eval_base,
            entry.quoted_summary.as_deref(),
            &entry.resolved_at_others,
        );

        let mut jev_prob_to_bot: Option<f64> = None;
        let mut jev_value_risk = false;
        let mut jev_hidden_meme = false;
        let mut followup_is_bystander = false;

        let mut peer_bot_names: Vec<String> = self
            .cfg
            .peer_bot_qq
            .iter()
            .map(|qq| self.buffer.resolve_qq_name(gid, &format!("QQ:{qq}")))
            .filter(|n| !n.is_empty() && !n.starts_with("QQ:"))
            .collect();
        peer_bot_names.sort();
        peer_bot_names.dedup();

        let mut jev_approved = false;
        let trigger = match jev_client
            .evaluate_group_air(
                Some(&jev_ctx_tail),
                jev_bot_memory.as_deref(),
                &peer_bot_names,
                &msg.sender_name,
                &eval_text,
            )
            .await
        {
            Ok(verdict) => {
                jev_approved = true;
                jev_prob_to_bot = Some(verdict.prob_to_bot);
                jev_value_risk = verdict.prob_value_risk >= 0.55;
                jev_hidden_meme = verdict.prob_hidden_meme >= 0.55;
                info!(
                    msg_id = %msg.platform_message_id,
                    provider = verdict.provider,
                    lines = entry.coalesced_lines.len(),
                    p_bot = format!("{:.2}", verdict.prob_to_bot),
                    p_peer_veto = format!("{:.2}", verdict.prob_peer_veto),
                    p_close = format!("{:.2}", verdict.prob_closing),
                    p_hook = format!("{:.2}", verdict.prob_open_hook),
                    p_risk = format!("{:.2}", verdict.prob_value_risk),
                    p_meme = format!("{:.2}", verdict.prob_hidden_meme),
                    jev_ms = format!("{:.1}", verdict.latency_ms),
                    followup_active = ctx.followup_was_active,
                    is_peer_bot = entry.is_peer_bot,
                    "SystemOne Jev 6 维 Rubric 读空气判定完成"
                );
                let picked = if entry.is_peer_bot {
                    self.decide_peer_bot_air(gid, &msg, &verdict, ctx, step_ts)
                } else if ctx.followup_was_active {
                    self.decide_followup_air(
                        gid,
                        &msg,
                        &verdict,
                        &combined_eval_base,
                        entry.eligible_for_followup,
                        ctx,
                        &mut followup_is_bystander,
                        step_ts,
                    )
                } else {
                    self.decide_ambient_air(&msg, &verdict, &combined_eval_base, &peer_bot_names, entry.eligible_for_random, entry.is_reply_to_bot, ctx, step_ts)
                };
                match picked {
                    Some(t) => t,
                    None => return,
                }
            }
            Err(err) => {
                warn!(error = %err, "Jev 读空气接口异常，触发安全降级策略");
                if entry.is_peer_bot {
                    let _ = self.store.update_state(
                        &msg.dedup_key,
                        "filtered",
                        Some("peer_bot_jev_error_skip"),
                        step_ts,
                    );
                    return;
                }
                if msg.name_matched {
                    TriggerKind::GroupMention
                } else if ctx.in_peer_bot_yield {
                    self.mark_air_filtered(&msg.dedup_key, "peer_bot_conversation_yield", step_ts);
                    return;
                } else {
                    match self.fallback_ordinary_trigger(
                        &msg,
                        entry.eligible_for_random,
                        entry.eligible_for_followup && !msg.is_pure_forward,
                        ctx.followup_prob,
                        step_ts,
                    ) {
                        Some(t) => t,
                        None => return,
                    }
                }
            }
        };

        let batch = DispatchedBatch {
            latest_msg: msg,
            trigger,
            jev_approved,
            jev_prob_to_bot,
            jev_value_risk,
            jev_hidden_meme,
            followup_is_bystander,
            is_reply_to_bot: entry.is_reply_to_bot,
            is_peer_bot: entry.is_peer_bot,
            followup_was_active: ctx.followup_was_active,
            quoted_summary: entry.quoted_summary,
            quoted_images: entry.quoted_images,
            merged_images: entry.merged_images,
            has_voice_record: entry.has_voice_record,
            voice_msg_ids: entry.voice_msg_ids,
            coalesced_lines: entry.coalesced_lines,
            coalesced_msg_ids: entry.coalesced_msg_ids,
        };
        self.execute_batch(batch).await;
    }

    fn mark_air_filtered(&self, dedup_key: &str, reason: &str, ts: i64) {
        let _ = self.store.update_state(dedup_key, "filtered", Some(reason), ts);
    }

    fn decide_peer_bot_air(
        &self,
        gid: &str,
        msg: &NormalizedMessage,
        verdict: &JevVerdict,
        ctx: &AirGateContext,
        step_ts: i64,
    ) -> Option<TriggerKind> {
        if let Err(reason) = self.buffer.can_chime_peer_bot(gid, step_ts, 300, 300) {
            self.mark_air_filtered(&msg.dedup_key, reason, step_ts);
            return None;
        }
        if verdict.prob_value_risk >= 0.55 {
            self.mark_air_filtered(&msg.dedup_key, "jev_value_risk_veto", step_ts);
            return None;
        }
        // 注意：此处刻意不因 `in_peer_bot_yield` 否决同行 Bot 本身的消息——12s 避让窗是为了
        // 阻止 Bot 抢答人类对同行 Bot 的喊话，而同行 Bot 自己回复出来后应正常接受单轮接梗评审。
        if ctx.in_hard_chime_cd
            || verdict.prob_closing >= 0.45
            || verdict.prob_peer_veto >= 0.55
        {
            self.mark_air_filtered(&msg.dedup_key, "jev_peer_bot_stay_silent", step_ts);
            return None;
        }
        let peer_base_hook = if verdict.provider == "google" { 0.78 } else { 0.70 };
        if verdict.prob_open_hook >= peer_base_hook + ctx.recent_reply_penalty {
            let _ = self.store.update_state(&msg.dedup_key, "jev_peer_bot_chime_hit", None, step_ts);
            Some(TriggerKind::GroupRandom)
        } else {
            self.mark_air_filtered(&msg.dedup_key, "jev_peer_bot_stay_silent", step_ts);
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn decide_followup_air(
        &self,
        gid: &str,
        msg: &NormalizedMessage,
        verdict: &JevVerdict,
        combined_eval_base: &str,
        eligible_for_followup: bool,
        ctx: &AirGateContext,
        followup_is_bystander: &mut bool,
        step_ts: i64,
    ) -> Option<TriggerKind> {
        let is_same_partner = ctx.followup_partner.as_deref() == Some(msg.sender_id.as_str());
        if is_same_partner && verdict.prob_closing >= 0.55 {
            self.buffer
                .record_followup_silent_if_generation(gid, ctx.followup_generation);
            self.mark_air_filtered(&msg.dedup_key, "jev_partner_closing_ack", step_ts);
            return None;
        }
        let is_partner_question = is_same_partner
            && verdict.prob_to_bot >= 0.55
            && verdict.prob_peer_veto < 0.45
            && {
                let t = combined_eval_base.trim();
                t.contains('?') || t.contains('？') || t.ends_with('吗') || t.ends_with('呢') || t.ends_with('么')
            };

        let relevant_in_window = if is_same_partner && ctx.followup_is_mention_win {
            verdict.prob_closing < 0.55
                && verdict.prob_peer_veto < 0.50
                && (is_partner_question || (verdict.prob_to_bot >= 0.60 && verdict.prob_peer_veto < 0.45))
        } else if is_same_partner {
            verdict.prob_to_bot >= 0.75 && verdict.prob_peer_veto < 0.35 && verdict.prob_closing < 0.45
        } else if msg.name_matched {
            // 保温窗内另一位群友明确呼唤机器人名字，采用与常规叫名一致的宽松门槛，不误当路人拦截
            verdict.prob_to_bot >= 0.62 && verdict.prob_peer_veto < 0.48 && verdict.prob_closing < 0.55
        } else {
            *followup_is_bystander = true;
            let min_p = if ctx.followup_is_mention_win { 0.85 } else { 0.88 };
            verdict.prob_to_bot >= min_p && verdict.prob_peer_veto < 0.30 && verdict.prob_closing < 0.45
        };

        if relevant_in_window && eligible_for_followup {
            let _ = self.store.update_state(&msg.dedup_key, "jev_followup_triggered", None, step_ts);
            if msg.name_matched && verdict.prob_to_bot >= 0.82 && verdict.prob_peer_veto < 0.55 {
                Some(TriggerKind::GroupMention)
            } else {
                Some(TriggerKind::GroupFollowUp)
            }
        } else {
            self.mark_air_filtered(&msg.dedup_key, "jev_bystander_skip_keep_window", step_ts);
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn decide_ambient_air(
        &self,
        msg: &NormalizedMessage,
        verdict: &JevVerdict,
        combined_eval_base: &str,
        peer_bot_names: &[String],
        eligible_for_random: bool,
        is_reply_to_bot: bool,
        ctx: &AirGateContext,
        step_ts: i64,
    ) -> Option<TriggerKind> {
        if verdict.prob_closing >= 0.55 {
            self.mark_air_filtered(&msg.dedup_key, "jev_closing_veto", step_ts);
            return None;
        }
        if verdict.prob_peer_veto >= 0.60 && verdict.prob_to_bot < 0.68 {
            self.mark_air_filtered(&msg.dedup_key, "jev_peer_chat_veto", step_ts);
            return None;
        }
        if verdict.prob_value_risk >= 0.55 && verdict.prob_to_bot < 0.65 {
            self.mark_air_filtered(&msg.dedup_key, "jev_value_risk_veto", step_ts);
            return None;
        }
        if ctx.in_peer_bot_yield && !msg.name_matched && !is_reply_to_bot {
            self.mark_air_filtered(&msg.dedup_key, "peer_bot_conversation_yield", step_ts);
            return None;
        }
        if verdict.prob_to_bot >= 0.62 && verdict.prob_peer_veto < 0.48 {
            let _ = self.store.update_state(&msg.dedup_key, "jev_implicit_mention", None, step_ts);
            // 未 @、未引用、未叫名字的纯语义猜测最高只走 GroupFollowUp（保留 <NO_REPLY> 退路），避免把群友泛泛吐槽逼成必答。
            return Some(if msg.name_matched {
                TriggerKind::GroupMention
            } else {
                TriggerKind::GroupFollowUp
            });
        }
        if ctx.in_peer_bot_yield {
            self.mark_air_filtered(&msg.dedup_key, "peer_bot_conversation_yield", step_ts);
            return None;
        }
        if !ctx.in_hard_chime_cd
            && eligible_for_random
            && verdict.prob_peer_veto < 0.58
            && verdict.prob_closing < 0.45
        {
            let base_hook = if verdict.provider == "google" { 0.72 } else { 0.70 };
            let peer_topic_penalty = if is_peer_bot_focused_text(combined_eval_base, &self.cfg.bot_aliases, peer_bot_names) { 0.16 } else { 0.0 };
            if verdict.prob_open_hook >= base_hook + ctx.recent_reply_penalty + peer_topic_penalty {
                let _ = self.store.update_state(&msg.dedup_key, "jev_funny_chime_hit", None, step_ts);
                return Some(TriggerKind::GroupRandom);
            }
        }
        self.mark_air_filtered(&msg.dedup_key, "jev_stay_silent", step_ts);
        None
    }

    pub(super) fn fallback_ordinary_trigger(
        &self,
        msg: &NormalizedMessage,
        eligible_for_random: bool,
        eligible_for_followup: bool,
        followup_prob: Option<f64>,
        step_ts: i64,
    ) -> Option<TriggerKind> {
        if eligible_for_followup && followup_prob.is_some() {
            let prob = followup_prob.unwrap_or(0.0);
            let hit = if prob >= 1.0 {
                true
            } else if prob <= 0.0 {
                false
            } else {
                let roll =
                    (self.sample_roller)(msg).unwrap_or_else(|| rand::thread_rng().gen::<f64>());
                roll < prob
            };
            if hit {
                let _ = self
                    .store
                    .update_state(&msg.dedup_key, "followup_triggered", None, step_ts);
                return Some(TriggerKind::GroupFollowUp);
            }
            let _ = self.store.update_state(
                &msg.dedup_key,
                "filtered",
                Some("followup_prob_decay_skip"),
                step_ts,
            );
            return None;
        }

        if !eligible_for_random {
            let _ = self.store.update_state(
                &msg.dedup_key,
                "filtered",
                Some("low_content_or_media_skip_random"),
                step_ts,
            );
            return None;
        }

        let roll_override = (self.sample_roller)(msg);
        match self.store.get_or_draw_sample(
            &msg.dedup_key,
            self.cfg.random_reply_rate,
            roll_override,
            step_ts,
        ) {
            Ok((_, true)) => Some(TriggerKind::GroupRandom),
            Ok((_, false)) => None,
            Err(err) => {
                error!(error = %err, "记录本地抽样状态失败");
                None
            }
        }
    }
}
