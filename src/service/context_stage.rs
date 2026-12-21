use super::{BridgeService, DispatchedBatch};
use crate::media::ResolvedImage;
use crate::models::{NormalizedMessage, Scene, TriggerKind};
use crate::store::RecalledMemorySplit;
use crate::vcp::{is_dashscope_backend, SemanticRouteHint};
use tracing::{info, warn};

pub(super) const RANDOM_IMAGE_REPLIED_COOLDOWN_SECS: i64 = 6 * 3600;
pub(super) const RANDOM_IMAGE_REJECTED_COOLDOWN_SECS: i64 = 3600;

pub(super) struct JevIntentOutcome {
    pub(super) route_hint: Option<SemanticRouteHint>,
    pub(super) wants_voice: bool,
    pub(super) wants_recent_image: bool,
}

impl BridgeService {
    pub(super) fn load_private_history_and_fold(
        &self,
        msg: &NormalizedMessage,
        now_ts: i64,
    ) -> Vec<(String, String)> {
        if msg.scene != Scene::Private {
            return Vec::new();
        }
        let scope = msg.session_key();
        match self.store.load_private_chunked_window(
            &scope,
            self.cfg.private_window_min,
            self.cfg.private_window_max,
            now_ts,
        ) {
            Ok((pairs, trimmed, trimmed_upper_id)) => {
                if trimmed && trimmed_upper_id > 0 && self.cfg.enable_long_term_memory {
                    // 不在异步折叠完成前提前空耗 force_refresh，待 episode_fold 落盘后再置 force_refresh=true 拉入新胶囊
                    self.spawn_overflow_episode_fold(scope, None, trimmed_upper_id);
                }
                pairs
            }
            Err(_) => self
                .store
                .recent_private_turns(&scope, self.cfg.private_window_min)
                .unwrap_or_default(),
        }
    }

    pub(super) fn recall_batch_memory(
        &self,
        msg: &NormalizedMessage,
        batch: &DispatchedBatch,
        effective_text: &str,
        private_history: &[(String, String)],
        reserve_ts: i64,
    ) -> RecalledMemorySplit {
        if !self.cfg.enable_long_term_memory {
            return RecalledMemorySplit::default();
        }
        let scope = msg.session_key();
        if let Some(gid) = msg.group_id.as_deref() {
            let ctx_state = self.store.get_context_state(&scope).unwrap_or_default();
            let target_upper = ctx_state.window_start_id.saturating_sub(1);
            if target_upper > ctx_state.episode_cursor_id {
                self.spawn_overflow_episode_fold(scope.clone(), Some(gid.to_string()), target_upper);
            }
        }
        let (layer1_stable, layer1_episodes, oldest_active_id, core_note_keys) =
            self.get_or_refresh_layer1_memory(&scope, msg.group_id.as_deref(), reserve_ts);
        let mut query_blob = match msg.group_id.as_deref() {
            Some(gid) => {
                let recent_human = self.buffer.recent_human_contents_excluding(
                    gid,
                    12,
                    &batch.coalesced_msg_ids,
                    &self.cfg.bot_qq,
                    &self.cfg.peer_bot_qq,
                    &self.cfg.blocked_bot_qq,
                );
                if recent_human.is_empty() {
                    effective_text.to_string()
                } else {
                    format!("{effective_text}\n{recent_human}")
                }
            }
            None => {
                let hist: String = private_history
                    .iter()
                    .rev()
                    .filter(|(role, _)| role == "user")
                    .take(4)
                    .map(|(_, c)| c.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                if hist.is_empty() {
                    effective_text.to_string()
                } else {
                    format!("{effective_text}\n{hist}")
                }
            }
        };
        if let Some(q) = batch.quoted_summary.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            query_blob.push('\n');
            query_blob.push_str(q);
        }

        let mut dynamic_parts: Vec<String> = Vec::new();
        if let Ok(Some(notes_blk)) = self.store.recall_dynamic_notes_excluding(
            &scope,
            &query_blob,
            reserve_ts,
            self.cfg.memory_max_recall_notes,
            &self.cfg.bot_aliases,
            &core_note_keys,
        ) {
            dynamic_parts.push(notes_blk);
        }

        if oldest_active_id > 1 {
            if let Ok(archived) = self.store.recall_archived_episodes(
                &scope,
                &query_blob,
                oldest_active_id,
                3,
                &self.cfg.bot_aliases,
            ) {
                if let Some(arch_blk) = self
                    .store
                    .format_episodes_block(&archived, "【更早的历史相关事件回忆】")
                {
                    dynamic_parts.push(arch_blk);
                }
            }
        }

        if msg.scene == Scene::Group {
            let mut focus_peers: Vec<String> = msg
                .mentioned_qqs
                .iter()
                .filter(|u| *u != &self.cfg.bot_qq && *u != &msg.sender_id)
                .cloned()
                .collect();
            if let Some(q) = batch.quoted_summary.as_deref() {
                if let Some(uid) = extract_quoted_qq_uid(q) {
                    if uid != self.cfg.bot_qq && uid != msg.sender_id && !focus_peers.contains(&uid)
                    {
                        focus_peers.push(uid);
                    }
                }
            }
            if let Ok(Some(rel_blk)) = self.store.build_speaker_relation_context(
                &scope,
                &msg.sender_id,
                &focus_peers,
                reserve_ts,
            ) {
                dynamic_parts.push(rel_blk);
            }
        }

        RecalledMemorySplit {
            static_prefix_block: layer1_stable,
            episodes_prefix_block: layer1_episodes,
            dynamic_notes_block: if dynamic_parts.is_empty() {
                None
            } else {
                Some(dynamic_parts.join("\n\n"))
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_jev_intent_route(
        &self,
        msg: &NormalizedMessage,
        trigger: TriggerKind,
        batch: &DispatchedBatch,
        effective_text: &str,
        effective_group_ctx: Option<&str>,
        private_history: &[(String, String)],
        resolved_images: &[ResolvedImage],
        photo_route_hint: Option<SemanticRouteHint>,
        has_recent_image_candidate: bool,
    ) -> JevIntentOutcome {
        let mut route_hint: Option<SemanticRouteHint> = if let Some(hint) = photo_route_hint {
            Some(hint)
        } else if batch.jev_prob_to_bot.is_some()
            || batch.followup_is_bystander
            || batch.jev_value_risk
            || batch.jev_hidden_meme
            || batch.is_peer_bot
        {
            Some(SemanticRouteHint {
                jev_prob_to_bot: batch.jev_prob_to_bot,
                followup_is_bystander: batch.followup_is_bystander,
                value_risk_neutral_mode: batch.jev_value_risk,
                replying_to_peer_bot: batch.is_peer_bot,
                suspected_hidden_meme: batch.jev_hidden_meme,
                ..Default::default()
            })
        } else {
            None
        };
        let mut jev_wants_voice = false;
        let mut jev_wants_recent_image = false;
        let is_target_dashscope = match msg.scene {
            Scene::Private => {
                is_dashscope_backend(&self.cfg.vcp_private_base_url, &self.cfg.vcp_private_agent)
            }
            Scene::Group => {
                is_dashscope_backend(&self.cfg.vcp_group_base_url, &self.cfg.vcp_group_agent)
            }
        };

        if is_target_dashscope && trigger != TriggerKind::GroupRandom {
            if let Some(jev_client) = self.jev.as_ref() {
                let ask_recent_image = resolved_images.is_empty() && has_recent_image_candidate;
                let route_ctx: Option<String> = match msg.scene {
                    Scene::Group => effective_group_ctx.map(str::to_string),
                    Scene::Private => format_private_route_tail(
                        private_history,
                        &msg.sender_name,
                        self.cfg.bot_primary_name(),
                        if ask_recent_image { 10 } else { 6 },
                    ),
                };
                match jev_client
                    .evaluate_intent_route(
                        route_ctx.as_deref(),
                        &msg.sender_name,
                        effective_text,
                        resolved_images,
                        ask_recent_image,
                    )
                    .await
                {
                    Ok(rv) => {
                        let value_risk_neutral =
                            batch.jev_value_risk || rv.prob_value_risk >= 0.55;
                        let suspected_hidden_meme =
                            batch.jev_hidden_meme || rv.prob_hidden_meme >= 0.55;
                        let force_search = rv.prob_fact_check >= 0.50
                            || (value_risk_neutral
                                && msg.scene == Scene::Group
                                && rv.prob_fact_check >= 0.35);
                        let use_max = rv.prob_flagship_max >= 0.50
                            || (msg.scene == Scene::Private && rv.prob_fact_check >= 0.75);
                        jev_wants_voice = rv.prob_wants_voice >= 0.60;
                        let fresh_own_photo = msg.group_id.as_deref().is_some_and(|gid| {
                            let ref_ts = if msg.timestamp > 0 { msg.timestamp } else { self.now_ts() };
                            !self
                                .buffer
                                .recent_sender_images(gid, &msg.sender_id, ref_ts, 15, true)
                                .1
                                .is_empty()
                        });
                        let img_threshold = if fresh_own_photo { 0.18 } else { 0.55 };
                        jev_wants_recent_image = ask_recent_image && rv.prob_recent_image >= img_threshold;
                        info!(
                            msg_id = %msg.platform_message_id,
                            provider = rv.provider,
                            scene = msg.scene.as_str(),
                            p_fact = format!("{:.2}", rv.prob_fact_check),
                            p_max = format!("{:.2}", rv.prob_flagship_max),
                            p_voice = format!("{:.2}", rv.prob_wants_voice),
                            p_risk = format!("{:.2}", rv.prob_value_risk),
                            p_meme = format!("{:.2}", rv.prob_hidden_meme),
                            p_img = format!("{:.2}", rv.prob_recent_image),
                            use_max = use_max,
                            force_search = force_search,
                            neutral_mode = value_risk_neutral,
                            hidden_meme = suspected_hidden_meme,
                            recall_img = jev_wants_recent_image,
                            jev_ms = format!("{:.1}", rv.latency_ms),
                            "SystemOne Jev 全语义意图路由完成"
                        );
                        route_hint = Some(SemanticRouteHint {
                            use_flagship_max: Some(use_max),
                            enable_thinking: Some(use_max),
                            force_web_search: Some(force_search),
                            skip_vision_relay_gate: false,
                            jev_prob_to_bot: batch.jev_prob_to_bot,
                            followup_is_bystander: batch.followup_is_bystander,
                            value_risk_neutral_mode: value_risk_neutral,
                            replying_to_peer_bot: batch.is_peer_bot,
                            suspected_hidden_meme,
                        });
                    }
                    Err(err) => {
                        warn!(
                            msg_id = %msg.platform_message_id,
                            error = %err,
                            "SystemOne Jev 意图路由异常，已无感降级回本地默认路由"
                        );
                    }
                }
            }
        }
        JevIntentOutcome {
            route_hint,
            wants_voice: jev_wants_voice,
            wants_recent_image: jev_wants_recent_image,
        }
    }

    /// 群聊 `GroupRandom` 纯图复读 SHA-256 指纹冷却：同一张静态图在近期已主动回复(6h)或被门禁拒评(1h)后，
    /// 再次纯图复读直接零开销跳过，不重复烧门禁与主脑；显式 `@` / 追问 / 带新文案配图不受影响。
    pub(super) fn should_skip_duplicate_random_image(
        &self,
        msg: &NormalizedMessage,
        trigger: TriggerKind,
        effective_text: &str,
        resolved_images: &[ResolvedImage],
        now_ts: i64,
    ) -> bool {
        if msg.scene != Scene::Group
            || trigger != TriggerKind::GroupRandom
            || !effective_text.trim().is_empty()
            || resolved_images.is_empty()
        {
            return false;
        }
        let Some(gid) = msg.group_id.as_deref() else {
            return false;
        };
        let hashes: Vec<&str> = resolved_images
            .iter()
            .filter(|img| !img.is_sticker && !img.sha256.is_empty())
            .map(|img| img.sha256.as_str())
            .collect();
        if !self.buffer.is_random_image_in_cooldown(gid, &hashes, now_ts) {
            return false;
        }
        info!(
            msg_id = %msg.platform_message_id,
            group_id = gid,
            images = hashes.len(),
            "群友复读近期已处理过的相同图片，跳过重复主动看图"
        );
        let _ = self.store.update_state(
            &msg.dedup_key,
            "no_reply",
            Some("group_random_duplicate_image_skip"),
            now_ts,
        );
        true
    }

    pub(super) fn mark_group_random_images_cooldown(
        &self,
        msg: &NormalizedMessage,
        resolved_images: &[ResolvedImage],
        ttl_secs: i64,
        now_ts: i64,
    ) {
        if msg.scene != Scene::Group || resolved_images.is_empty() {
            return;
        }
        let Some(gid) = msg.group_id.as_deref() else {
            return;
        };
        let hashes: Vec<&str> = resolved_images
            .iter()
            .filter(|img| !img.is_sticker && !img.sha256.is_empty())
            .map(|img| img.sha256.as_str())
            .collect();
        if !hashes.is_empty() {
            self.buffer
                .mark_random_images_cooldown(gid, &hashes, ttl_secs, now_ts);
        }
    }

    /// 视觉 Flash 低成本前置晒图门禁（在 `reserve_dispatch_quota` 之前执行）：
    /// 拦截水图时仅记入 `relay_*` Token，不白扣 `group_model_calls` / `global_model_calls` / 随机体力。
    pub(super) async fn run_flash_photo_gate_pre_quota(
        &self,
        msg: &NormalizedMessage,
        batch: &DispatchedBatch,
        resolved_images: &[ResolvedImage],
    ) -> Option<Option<SemanticRouteHint>> {
        let scope = msg.session_key();
        match self
            .vcp
            .pre_screen_group_random_photo(&scope, resolved_images)
            .await
        {
            Ok((worth, usage)) => {
                let ts = self.now_ts();
                let _ = self.store.record_relay_usage(&usage, ts);
                if !worth {
                    self.mark_group_random_images_cooldown(
                        msg,
                        resolved_images,
                        RANDOM_IMAGE_REJECTED_COOLDOWN_SECS,
                        ts,
                    );
                    info!(
                        msg_id = %msg.platform_message_id,
                        relay_in = usage.relay_input_tokens,
                        "视觉 Flash 前置晒图初筛拦截无聊水图（零主模型配额消耗）"
                    );
                    let _ = self.store.update_state(
                        &msg.dedup_key,
                        "no_reply",
                        Some("vision_flash_photo_skip"),
                        ts,
                    );
                    return None;
                }
                Some(Some(SemanticRouteHint {
                    skip_vision_relay_gate: true,
                    jev_prob_to_bot: batch.jev_prob_to_bot,
                    followup_is_bystander: batch.followup_is_bystander,
                    value_risk_neutral_mode: batch.jev_value_risk,
                    replying_to_peer_bot: batch.is_peer_bot,
                    suspected_hidden_meme: batch.jev_hidden_meme,
                    ..Default::default()
                }))
            }
            Err(err) => {
                warn!(
                    msg_id = %msg.platform_message_id,
                    error = %err,
                    "视觉 Flash 前置晒图初筛异常，保守跳过避免白扣主模型配额"
                );
                let _ = self.store.update_state(
                    &msg.dedup_key,
                    "no_reply",
                    Some("vision_flash_photo_gate_failed"),
                    self.now_ts(),
                );
                None
            }
        }
    }
}

fn format_private_route_tail(
    private_history: &[(String, String)],
    sender_name: &str,
    bot_name: &str,
    max_turns: usize,
) -> Option<String> {
    if private_history.is_empty() {
        return None;
    }
    let start = private_history.len().saturating_sub(max_turns);
    let lines: Vec<String> = private_history[start..]
        .iter()
        .map(|(r, c)| {
            if r == "user" {
                format!("{sender_name}: {c}")
            } else {
                format!("{bot_name}(AI): {c}")
            }
        })
        .collect();
    Some(lines.join("\n"))
}

fn extract_quoted_qq_uid(quoted_summary: &str) -> Option<String> {
    let idx = quoted_summary.find("(QQ:")?;
    let rest = &quoted_summary[idx + 4..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    (!digits.is_empty()).then_some(digits)
}
