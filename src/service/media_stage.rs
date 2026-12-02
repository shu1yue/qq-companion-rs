use super::heuristics::mentions_visual_reference;
use super::{BridgeService, DispatchedBatch};
use crate::media::{resolve_image_attachment, ResolvedImage};
use crate::models::{MediaAttachment, NormalizedMessage, Scene, TriggerKind, VcpUsage};
use crate::util::{local_fixed_offset, lock_unpoisoned};
use crate::vcp::{is_dashscope_backend, SemanticRouteHint};
use crate::video::{extract_bili_ref, extract_media_id_token, BiliRef, MediaTarget};
use chrono::TimeZone;
use tracing::{info, warn};

const UNEXPLICIT_IMAGE_RECALL_SECS: i64 = 25;
const RECENT_MULTI_IMAGE_RECALL_SECS: i64 = 90;
const EXPLICIT_SENDER_IMAGE_RECALL_SECS: i64 = 180;
const EXPLICIT_GROUP_IMAGE_RECALL_SECS: i64 = 300;

pub(super) struct RecentImageCandidate {
    msg_ids: Vec<String>,
    items: Vec<(Option<String>, MediaAttachment)>,
}

impl BridgeService {
    pub(super) fn is_target_dashscope_for(&self, scene: Scene) -> bool {
        match scene {
            Scene::Private => {
                is_dashscope_backend(&self.cfg.vcp_private_base_url, &self.cfg.vcp_private_agent)
            }
            Scene::Group => {
                is_dashscope_backend(&self.cfg.vcp_group_base_url, &self.cfg.vcp_group_agent)
            }
        }
    }

    /// 解析本轮多模态图片：
    /// - 本条直带/引用图片直接解析；
    /// - 启用 Jev 语义路由且非 `GroupRandom` 时，历史图片回溯全权交由 Jev `refers_to_recent_image` 语义裁决，
    ///   不再由 `mentions_visual_reference` 死词表抢跑误捞；仅无 Jev 或 `GroupRandom` 时保留离线兜底。
    pub(super) async fn resolve_batch_images(
        &self,
        msg: &NormalizedMessage,
        trigger: TriggerKind,
        batch: &DispatchedBatch,
        effective_text: &mut String,
        reserve_ts: i64,
    ) -> Option<(Vec<ResolvedImage>, Vec<String>, bool)> {
        let mut target_image_atts: Vec<MediaAttachment> = Vec::new();
        let mut consumed_msg_ids: Vec<String> = Vec::new();
        let jev_handles_recent_image = self.jev.is_some()
            && trigger != TriggerKind::GroupRandom
            && self.is_target_dashscope_for(msg.scene);

        if self.cfg.enable_image {
            let ref_ts = if msg.timestamp > 0 {
                msg.timestamp
            } else {
                reserve_ts
            };
            if msg.scene == Scene::Private {
                if !batch.quoted_images.is_empty() {
                    target_image_atts.extend(batch.quoted_images.iter().cloned());
                }
                if !batch.merged_images.is_empty() {
                    target_image_atts.extend(batch.merged_images.iter().cloned());
                    // 仅真图更新 last_private_images，防止随手发表情包顶掉刚发出的截图
                    let non_stickers: Vec<MediaAttachment> = batch
                        .merged_images
                        .iter()
                        .filter(|m| !m.is_sticker)
                        .cloned()
                        .collect();
                    if !non_stickers.is_empty() {
                        *lock_unpoisoned(&self.last_private_images) = Some((ref_ts, non_stickers));
                    }
                } else if !jev_handles_recent_image
                    && target_image_atts.is_empty()
                    && mentions_visual_reference(effective_text)
                {
                    if let Some((ts, imgs)) = lock_unpoisoned(&self.last_private_images).clone() {
                        if ts <= ref_ts && ref_ts - ts <= EXPLICIT_GROUP_IMAGE_RECALL_SECS {
                            target_image_atts = imgs;
                        }
                    }
                }
            } else {
                // 群聊支持“引用旧图 + 附带新图”同时送审对比，优先取真图
                let real_photos: Vec<MediaAttachment> = batch
                    .merged_images
                    .iter()
                    .filter(|m| !m.is_sticker)
                    .cloned()
                    .collect();
                if !batch.quoted_images.is_empty() || !real_photos.is_empty() {
                    target_image_atts.extend(batch.quoted_images.iter().cloned());
                    if !real_photos.is_empty() {
                        target_image_atts.extend(real_photos);
                        consumed_msg_ids.extend(batch.coalesced_msg_ids.iter().cloned());
                    }
                } else if !jev_handles_recent_image {
                    if let Some(gid) = msg.group_id.as_deref() {
                        let explicit_visual = mentions_visual_reference(effective_text);
                        if explicit_visual {
                            let (mid, imgs) = self.buffer.recent_sender_images(
                                gid,
                                &msg.sender_id,
                                ref_ts,
                                EXPLICIT_SENDER_IMAGE_RECALL_SECS,
                                false,
                            );
                            if !imgs.is_empty() {
                                target_image_atts = imgs;
                                if let Some(id) = mid {
                                    consumed_msg_ids.push(id);
                                }
                            } else {
                                let (gmid, gimgs) = self.buffer.recent_group_images(
                                    gid,
                                    ref_ts,
                                    EXPLICIT_GROUP_IMAGE_RECALL_SECS,
                                    false,
                                );
                                target_image_atts = gimgs;
                                if let Some(id) = gmid {
                                    consumed_msg_ids.push(id);
                                }
                            }
                        } else {
                            let (mid, imgs) = self.buffer.recent_sender_images(
                                gid,
                                &msg.sender_id,
                                ref_ts,
                                UNEXPLICIT_IMAGE_RECALL_SECS,
                                true,
                            );
                            if !imgs.is_empty() {
                                target_image_atts = imgs;
                                if let Some(id) = mid {
                                    consumed_msg_ids.push(id);
                                }
                            }
                        }
                    }
                }
                if target_image_atts.is_empty()
                    && !batch.merged_images.is_empty()
                    && trigger == TriggerKind::GroupMention
                    && (effective_text.trim().is_empty()
                        || mentions_visual_reference(effective_text))
                {
                    target_image_atts.extend(batch.merged_images.iter().cloned());
                }
            }
        }

        let has_direct_or_quoted_img = !batch.quoted_images.is_empty()
            || batch.merged_images.iter().any(|m| !m.is_sticker);
        let resolved_images = self.download_image_attachments(&target_image_atts).await;
        if !target_image_atts.is_empty() && resolved_images.is_empty() {
            if effective_text.trim().is_empty()
                || (trigger == TriggerKind::GroupRandom && has_direct_or_quoted_img)
            {
                warn!(
                    msg_id = %msg.platform_message_id,
                    trigger = ?trigger,
                    "附带或引用图片加载/解析失败且未显式点名，跳过调用避免图裂瞎编锐评"
                );
                let _ = self
                    .store
                    .mark_pre_model_failed(&msg.dedup_key, "image_fetch_failed", reserve_ts);
                return None;
            }
            if has_direct_or_quoted_img || trigger != TriggerKind::GroupRandom {
                effective_text.push_str("\n（注：对方附带或引用了一张图片但网络加载失败了，请如实说明没刷出来，千万不要瞎编图片内容）");
            }
        }

        let to_consume = if resolved_images.is_empty() {
            Vec::new()
        } else {
            consumed_msg_ids
        };
        Some((resolved_images, to_consume, has_direct_or_quoted_img))
    }

    async fn download_image_attachments(&self, atts: &[MediaAttachment]) -> Vec<ResolvedImage> {
        let mut resolved = Vec::new();
        if atts.is_empty() {
            return resolved;
        }
        if let Ok(_media_permit) = self.media_sem.acquire().await {
            for att in atts.iter().take(self.cfg.max_images_per_message.max(1)) {
                if let Some(img) = resolve_image_attachment(
                    &self.media_http,
                    &self.ws_hub,
                    att,
                    self.cfg.image_max_bytes,
                    self.ws_ack_timeout,
                )
                .await
                {
                    resolved.push(img);
                }
            }
        }
        resolved
    }

    fn format_recalled_image_label(&self, sender_name: &str, ts: i64) -> Option<String> {
        let sender = sender_name.trim();
        let time_str = local_fixed_offset(self.cfg.timezone_offset_hours)
            .timestamp_opt(ts, 0)
            .single()
            .map(|dt| dt.format("%H:%M:%S").to_string())
            .unwrap_or_default();
        match (time_str.is_empty(), sender.is_empty()) {
            (false, false) => Some(format!("{time_str} {sender}发")),
            (false, true) => Some(time_str),
            (true, false) => Some(format!("{sender}发")),
            (true, true) => None,
        }
    }

    /// 查找本会话近期可供 Jev 语义路由按需补捞的历史正经图片候选：
    /// - 群聊 90 秒内若连续出现多张正经图，按旧->新最多一并补捞最近 2 张并带时间/发送人标注，避免指鹿为马；
    /// - 否则沿用“同发言人 180s 优先 / 本群或私聊 300s 兜底”。
    pub(super) fn find_recent_image_candidate(
        &self,
        msg: &NormalizedMessage,
        reserve_ts: i64,
    ) -> Option<RecentImageCandidate> {
        if !self.cfg.enable_image {
            return None;
        }
        let ref_ts = if msg.timestamp > 0 {
            msg.timestamp
        } else {
            reserve_ts
        };
        if msg.scene == Scene::Private {
            let (ts, imgs) = lock_unpoisoned(&self.last_private_images).clone()?;
            if ts <= ref_ts && ref_ts - ts <= EXPLICIT_GROUP_IMAGE_RECALL_SECS && !imgs.is_empty() {
                return Some(RecentImageCandidate {
                    msg_ids: Vec::new(),
                    items: imgs.into_iter().map(|att| (None, att)).collect(),
                });
            }
            return None;
        }
        let gid = msg.group_id.as_deref()?;
        let multi = self
            .buffer
            .recent_group_image_entries(gid, ref_ts, RECENT_MULTI_IMAGE_RECALL_SECS, 2);
        if multi.len() >= 2 {
            let mut msg_ids = Vec::with_capacity(multi.len());
            let mut items = Vec::with_capacity(multi.len());
            for (mid, sender, ts, imgs) in multi {
                if let Some(first_att) = imgs.into_iter().next() {
                    if !mid.is_empty() {
                        msg_ids.push(mid);
                    }
                    let lbl = self.format_recalled_image_label(&sender, ts);
                    items.push((lbl, first_att));
                }
            }
            if !items.is_empty() {
                return Some(RecentImageCandidate { msg_ids, items });
            }
        }
        let (mid, imgs) = self.buffer.recent_sender_images(
            gid,
            &msg.sender_id,
            ref_ts,
            EXPLICIT_SENDER_IMAGE_RECALL_SECS,
            false,
        );
        if !imgs.is_empty() {
            return Some(RecentImageCandidate {
                msg_ids: mid.into_iter().collect(),
                items: imgs.into_iter().map(|att| (None, att)).collect(),
            });
        }
        let latest = self
            .buffer
            .recent_group_image_entries(gid, ref_ts, EXPLICIT_GROUP_IMAGE_RECALL_SECS, 1);
        if let Some((gmid, sender, ts, gimgs)) = latest.into_iter().next() {
            let lbl = self.format_recalled_image_label(&sender, ts);
            return Some(RecentImageCandidate {
                msg_ids: (!gmid.is_empty()).then_some(gmid).into_iter().collect(),
                items: gimgs.into_iter().map(|att| (lbl.clone(), att)).collect(),
            });
        }
        None
    }

    /// Jev 语义路由确认用户在指向前文图片后，按需下载并挂载历史原图，彻底告别关键词词表打地鼠。
    pub(super) async fn maybe_recall_jev_recent_images(
        &self,
        msg: &NormalizedMessage,
        wants_recent_image: bool,
        candidate: Option<RecentImageCandidate>,
        effective_text: &mut String,
    ) -> (Vec<ResolvedImage>, Vec<String>) {
        if !wants_recent_image {
            return (Vec::new(), Vec::new());
        }
        let Some(cand) = candidate else {
            return (Vec::new(), Vec::new());
        };
        let cap = self.cfg.max_images_per_message.max(1);
        let mut resolved = Vec::new();
        if let Ok(_media_permit) = self.media_sem.acquire().await {
            for (label, att) in cand.items.into_iter().take(cap) {
                if let Some(mut img) = resolve_image_attachment(
                    &self.media_http,
                    &self.ws_hub,
                    &att,
                    self.cfg.image_max_bytes,
                    self.ws_ack_timeout,
                )
                .await
                {
                    img.label = label;
                    resolved.push(img);
                }
            }
        }
        if !resolved.is_empty() {
            info!(
                msg_id = %msg.platform_message_id,
                recalled_images = resolved.len(),
                "Jev 语义路由命中前文图片指代，已自动补捞历史图片原图"
            );
            (resolved, cand.msg_ids)
        } else {
            effective_text.push_str("\n（注：对方附带或引用了一张图片但网络加载失败了，请如实说明没刷出来，千万不要瞎编图片内容）");
            (Vec::new(), Vec::new())
        }
    }

    /// 免费 Google Jev 原生多模态晒图门禁（前置到配额预占之前，注入近期自身发言防复读）。
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_google_photo_gate_pre_quota(
        &self,
        msg: &NormalizedMessage,
        trigger: TriggerKind,
        batch: &DispatchedBatch,
        effective_text: &str,
        resolved_images: &[ResolvedImage],
        now_ts: i64,
    ) -> Option<Option<SemanticRouteHint>> {
        if self.should_skip_duplicate_random_image(
            msg,
            trigger,
            effective_text,
            resolved_images,
            now_ts,
        ) {
            return None;
        }
        let is_target_dashscope = self.is_target_dashscope_for(msg.scene);
        let has_google_mm = self.jev.as_ref().is_some_and(|j| j.supports_multimodal());
        if !((is_target_dashscope || has_google_mm)
            && msg.scene == Scene::Group
            && trigger == TriggerKind::GroupRandom
            && !resolved_images.is_empty())
        {
            return Some(None);
        }
        if effective_text.trim().is_empty()
            && resolved_images.iter().filter(|img| !img.is_sticker).all(|img| img.mime == "image/gif")
        {
            info!(msg_id = %msg.platform_message_id, "未 @ 的纯 GIF 动图按动态表情包静默拦截，不再降级给视觉 Flash 主动晒图");
            let _ = self.store.update_state(&msg.dedup_key, "no_reply", Some("group_random_gif_sticker_skip"), self.now_ts());
            return None;
        }
        let Some(jev_client) = self.jev.as_ref().filter(|j| j.supports_multimodal()) else {
            if is_target_dashscope && !self.cfg.vcp_vision_agent.trim().is_empty() {
                return self.run_flash_photo_gate_pre_quota(msg, batch, resolved_images).await;
            }
            return Some(None);
        };
        let (short_ctx, bot_mem) = match msg.group_id.as_deref() {
            Some(gid) => (
                Some(self.buffer.format_for_prompt_excluding(
                    gid,
                    12,
                    &batch.coalesced_msg_ids,
                )),
                self.build_jev_recent_memory_snippet(gid, now_ts),
            ),
            None => (None, None),
        };

        match jev_client
            .evaluate_group_photo_worth_comment(
                short_ctx.as_deref(),
                bot_mem.as_deref(),
                &msg.sender_name,
                effective_text,
                resolved_images,
            )
            .await
        {
            Ok(pv) => {
                let value_risk_veto = pv.prob_value_risk >= 0.55;
                let worth =
                    !value_risk_veto && pv.prob_sticker < 0.55 && pv.prob_worth_comment >= 0.68;
                let force_search = pv.prob_fact_check >= 0.55;
                let suspected_hidden_meme = batch.jev_hidden_meme || pv.prob_hidden_meme >= 0.55;
                info!(
                    msg_id = %msg.platform_message_id,
                    provider = pv.provider,
                    p_sticker = format!("{:.2}", pv.prob_sticker),
                    p_worth = format!("{:.2}", pv.prob_worth_comment),
                    p_fact = format!("{:.2}", pv.prob_fact_check),
                    p_risk = format!("{:.2}", pv.prob_value_risk),
                    p_meme = format!("{:.2}", pv.prob_hidden_meme),
                    worth = worth,
                    force_search = force_search,
                    hidden_meme = suspected_hidden_meme,
                    jev_ms = format!("{:.1}", pv.latency_ms),
                    "Google Jev 原生多模态晒图门禁判定完成"
                );
                if !worth {
                    let ts = self.now_ts();
                    self.mark_group_random_images_cooldown(
                        msg,
                        resolved_images,
                        super::context_stage::RANDOM_IMAGE_REJECTED_COOLDOWN_SECS,
                        ts,
                    );
                    let reason = if value_risk_veto {
                        "google_jev_photo_value_risk_skip"
                    } else {
                        "google_jev_photo_skip"
                    };
                    let _ = self
                        .store
                        .update_state(&msg.dedup_key, "no_reply", Some(reason), ts);
                    return None;
                }
                Some(Some(SemanticRouteHint {
                    use_flagship_max: None,
                    enable_thinking: if pv.prob_fact_check >= 0.65 {
                        Some(true)
                    } else {
                        None
                    },
                    force_web_search: Some(force_search),
                    skip_vision_relay_gate: true,
                    jev_prob_to_bot: batch.jev_prob_to_bot,
                    followup_is_bystander: batch.followup_is_bystander,
                    value_risk_neutral_mode: batch.jev_value_risk,
                    replying_to_peer_bot: batch.is_peer_bot,
                    suspected_hidden_meme,
                }))
            }
            Err(err) => {
                let has_google_supported = resolved_images.iter().any(|img| {
                    !img.is_sticker
                        && img.byte_len <= 2_400_000
                        && matches!(img.mime, "image/jpeg" | "image/png" | "image/webp")
                });
                let has_oversized_static_photo = resolved_images.iter().any(|img| {
                    !img.is_sticker
                        && img.byte_len > 2_400_000
                        && matches!(img.mime, "image/jpeg" | "image/png" | "image/webp")
                });
                // 仅 >2.4MB 的真实静态原图平滑降级给视觉 Flash 复审；纯 GIF 动图绝不绕过表情包门禁；
                // 若是文本读空气已放行但附带/引用了表情包或 GIF，则继续文本回复。
                if is_target_dashscope
                    && !has_google_supported
                    && has_oversized_static_photo
                    && !self.cfg.vcp_vision_agent.trim().is_empty()
                {
                    info!(
                        msg_id = %msg.platform_message_id,
                        "静态原图超 2.4MB，Google 晒图门禁平滑降级给视觉 Flash 前置初筛"
                    );
                    return self
                        .run_flash_photo_gate_pre_quota(msg, batch, resolved_images)
                        .await;
                }
                if !has_oversized_static_photo && !effective_text.trim().is_empty() {
                    return Some(None);
                }
                warn!(
                    msg_id = %msg.platform_message_id,
                    error = %err,
                    "Google Jev 多模态晒图门禁异常，保守跳过回复避免随机水图白烧旗舰大脑"
                );
                let _ = self.store.update_state(
                    &msg.dedup_key,
                    "no_reply",
                    Some("google_jev_photo_gate_fallback_skip"),
                    self.now_ts(),
                );
                None
            }
        }
    }

    /// 统一媒体音画前置直达（私聊 / `@点名` / 跟进直接附带或引用视频时零工具轮自动看/听片；
    /// 未显式附带/引用的历史视频改由主脑按 `[媒体#M...]` 自主调用 `inspect_media`，不再靠关键词盲猜预拉）。
    pub(super) async fn resolve_batch_video_notes(
        &self,
        msg: &NormalizedMessage,
        trigger: TriggerKind,
        batch: &DispatchedBatch,
        effective_text: &str,
        now_ts: i64,
    ) -> (Option<String>, VcpUsage) {
        if !self.cfg.enable_video {
            return (None, VcpUsage::default());
        }
        let Some(vr) = self.vcp.video_relay() else {
            return (None, VcpUsage::default());
        };
        let scope = msg.session_key();

        let is_pre_inspectable_video = |mid: &str| {
            vr.registry()
                .find(&scope, mid)
                .is_some_and(|r| !matches!(r.target, MediaTarget::QqVoice { .. }))
        };
        let target_ref = if trigger == TriggerKind::GroupRandom {
            extract_bili_ref_as_string(effective_text).or_else(|| {
                extract_media_id_token(effective_text).filter(|mid| {
                    matches!(
                        vr.registry().find(&scope, mid).map(|r| r.target),
                        Some(MediaTarget::Bilibili { .. })
                    )
                })
            })
        } else {
            let direct_ref = extract_media_id_token(effective_text)
                .filter(|mid| is_pre_inspectable_video(mid))
                .or_else(|| extract_bili_ref_as_string(effective_text));
            let quoted_ref = if direct_ref.is_none() {
                batch.quoted_summary.as_deref().and_then(|q| {
                    extract_media_id_token(q)
                        .filter(|mid| is_pre_inspectable_video(mid))
                        .or_else(|| extract_bili_ref_as_string(q))
                })
            } else {
                None
            };
            direct_ref.or(quoted_ref)
        };

        let Some(target_ref) = target_ref else {
            return (None, VcpUsage::default());
        };

        match vr
            .inspect_media(
                &scope,
                &target_ref,
                None,
                Some(&self.store),
                now_ts,
            )
            .await
        {
            Ok(out) => (Some(out.formatted_text), out.usage),
            Err(err) => {
                warn!(
                    msg_id = %msg.platform_message_id,
                    media_ref = %target_ref,
                    error = %err,
                    "统一媒体前置音画分析失败，已注入失败提示避免主脑重复点播"
                );
                (
                    Some(format!(
                        "（该视频音画前置拉取失败：{err}；请直接基于已有标题/简介自然回复，严禁重复调用 inspect_media 或编造未看到的画面）"
                    )),
                    VcpUsage::default(),
                )
            }
        }
    }
}

fn extract_bili_ref_as_string(text: &str) -> Option<String> {
    extract_bili_ref(text).map(|r| match r {
        BiliRef::Bvid { bvid, page: Some(p) } if p > 1 => format!("{bvid}?p={p}"),
        BiliRef::Bvid { bvid, .. } => bvid,
        BiliRef::ShortUrl(url) => url,
    })
}
