use super::heuristics::{attach_thread_markers, build_media_label};
use super::BridgeService;
use crate::models::{MediaAttachment, MediaKind, NormalizedMessage, Scene};
use crate::normalizer::{
    matches_bot_alias, summarize_forward_nodes_with_media, summarize_onebot_msg_data,
};
use crate::video::{extract_bili_ref, extract_media_id_token, BiliRef, MediaTarget};
use std::time::Duration;
use tracing::{info, warn};

pub(super) struct ResolvedQuote {
    pub(super) summary: Option<String>,
    pub(super) images: Vec<MediaAttachment>,
    pub(super) is_reply_to_bot: bool,
}

impl BridgeService {
    /// 群聊独立语音条前置转写：让 Jev 读空气与群聊热窗都能真正“听见”语音内容并触发口头叫名。
    pub(super) async fn pre_transcribe_group_voice_if_needed(
        &self,
        msg: &mut NormalizedMessage,
        has_voice_record: bool,
        direct_trigger: &mut bool,
        eligible_for_random: &mut bool,
    ) {
        if msg.scene != Scene::Group
            || !has_voice_record
            || !msg.text.trim().is_empty()
            || msg.platform_message_id.is_empty()
        {
            return;
        }
        let Ok(Some(ptt_txt)) = self
            .ws_hub
            .fetch_ptt_text(
                &msg.platform_message_id,
                self.ws_ack_timeout.min(Duration::from_secs(4)),
            )
            .await
        else {
            return;
        };
        let clean_ptt = ptt_txt.trim();
        if clean_ptt.is_empty() {
            return;
        }
        info!(
            msg_id = %msg.platform_message_id,
            chars = clean_ptt.chars().count(),
            "群聊入站语音已前置转写，同步进入读空气与热窗上下文"
        );
        msg.text = format!("（语音消息）：{clean_ptt}");
        let lower_ptt = clean_ptt.to_lowercase();
        if self
            .cfg
            .bot_aliases
            .iter()
            .any(|a| matches_bot_alias(&lower_ptt, &a.to_lowercase()))
        {
            msg.name_matched = true;
            *direct_trigger = true;
            *eligible_for_random = false;
        }
    }

    /// 拉取并展开 QQ 合并转发消息：同时把内嵌的正经图片附件回收到 `msg.media`，
    /// 避免群友转发聊天记录+截图时图片丢失。
    pub(super) async fn expand_forward_messages(&self, msg: &mut NormalizedMessage) {
        let forward_ids: Vec<String> = msg
            .media
            .iter()
            .filter(|m| m.kind == MediaKind::Forward)
            .filter_map(|m| {
                m.file
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        if !msg.platform_message_id.is_empty() {
                            Some(msg.platform_message_id.clone())
                        } else {
                            None
                        }
                    })
            })
            .collect();
        if forward_ids.is_empty() {
            return;
        }

        let mut expanded_parts: Vec<String> = Vec::new();
        let mut extracted_images: Vec<MediaAttachment> = Vec::new();
        for fwd_id in forward_ids.into_iter().take(2) {
            let nodes_res = match self
                .ws_hub
                .fetch_forward_nodes(&fwd_id, self.ws_ack_timeout.min(Duration::from_secs(6)))
                .await
            {
                Ok(Some(nodes)) => Some(nodes),
                _ if !msg.platform_message_id.is_empty() && msg.platform_message_id != fwd_id => {
                    self.ws_hub
                        .fetch_forward_nodes(
                            &msg.platform_message_id,
                            self.ws_ack_timeout.min(Duration::from_secs(6)),
                        )
                        .await
                        .ok()
                        .flatten()
                }
                _ => None,
            };
            if let Some(nodes) = nodes_res {
                if let Some(fwd) = summarize_forward_nodes_with_media(&nodes, 12, 600) {
                    info!(
                        msg_id = %msg.platform_message_id,
                        forward_id = %fwd_id,
                        chars = fwd.text.chars().count(),
                        images = fwd.images.len(),
                        "成功拉取并解析 QQ 合并转发聊天记录"
                    );
                    expanded_parts.push(fwd.text);
                    for img in fwd.images {
                        if extracted_images.len() < 4 {
                            extracted_images.push(img);
                        }
                    }
                }
            } else {
                warn!(
                    msg_id = %msg.platform_message_id,
                    forward_id = %fwd_id,
                    "拉取 QQ 合并转发内容失败或为空，保留占位记录"
                );
            }
        }
        if expanded_parts.is_empty() {
            if msg.text.trim().is_empty() {
                msg.text = "[转发消息]".to_string();
            }
        } else {
            let joined = expanded_parts.join("\n");
            if msg.text.trim().is_empty() {
                msg.text = joined;
            } else {
                msg.text = format!("{}\n{joined}", msg.text.trim());
            }
        }
        if !extracted_images.is_empty() {
            msg.media.extend(extracted_images);
        }
    }

    /// 解析引用目标：优先查内存热窗；若群友引用了早于内存热窗的历史消息，自动走 OneBot 11 `get_msg` 兜底拉取！
    pub(super) async fn resolve_quoted_message(
        &self,
        gid: &str,
        scope: &str,
        reply_to_id: Option<&str>,
        now_ts: i64,
    ) -> ResolvedQuote {
        let Some(rid) = reply_to_id.filter(|s| !s.trim().is_empty()) else {
            return ResolvedQuote {
                summary: None,
                images: Vec::new(),
                is_reply_to_bot: false,
            };
        };

        let mut summary = if gid.is_empty() {
            None
        } else {
            self.buffer.find_message_summary(gid, rid)
        };
        let mut images = if self.cfg.enable_image && !gid.is_empty() {
            self.buffer.find_message_images(gid, rid)
        } else {
            Vec::new()
        };
        let mut is_reply_to_bot = !gid.is_empty() && self.buffer.is_bot_message_id(gid, rid);

        let need_get_msg_for_hydrated_img = self.cfg.enable_image
            && images.is_empty()
            && summary
                .as_deref()
                .is_some_and(|s| s.contains("[图片]") || s.contains("[未查看的历史图片]"));
        let quoted_media_missing = summary
            .as_deref()
            .and_then(extract_media_id_token)
            .is_some_and(|mid| {
                self.vcp
                    .video_relay()
                    .is_some_and(|vr| vr.registry().find(scope, &mid).is_none())
            });
        let need_get_msg_for_voice = self.cfg.enable_video
            && summary.as_deref().is_some_and(|s| {
                let is_voice = s.contains("[语音]")
                    || s.contains("[语音转写:")
                    || s.contains("（语音消息）")
                    || s.contains("| QQ语音]");
                is_voice && (!s.contains("[媒体#M") || quoted_media_missing)
            });
        let mut quoted_record_file: Option<String> = None;
        if summary.is_none() || need_get_msg_for_hydrated_img || need_get_msg_for_voice {
            if let Ok(Some(data)) = self
                .ws_hub
                .get_msg(rid, self.ws_ack_timeout.min(Duration::from_secs(3)))
                .await
            {
                if let Some(fb) =
                    summarize_onebot_msg_data(&data, &self.cfg.bot_qq, self.cfg.bot_primary_name())
                {
                    info!(
                        group_id = gid,
                        reply_to_id = rid,
                        is_bot = fb.is_bot_self,
                        images = fb.images.len(),
                        has_voice = fb.record_file.is_some(),
                        "通过 OneBot get_msg 兜底恢复被引用历史消息或旧媒体"
                    );
                    if summary.is_none() {
                        summary = Some(fb.summary_line);
                    }
                    if self.cfg.enable_image && images.is_empty() {
                        images = fb.images;
                    }
                    quoted_record_file = fb.record_file;
                    is_reply_to_bot |= fb.is_bot_self;
                }
            }
        }

        // 若被引用消息是未转写的语音条，主动通过 NapCat 转文字让模型听清原语音
        if self.cfg.enable_asr
            && summary
                .as_deref()
                .is_some_and(|s| s.contains("[语音]") && !s.contains("语音消息"))
        {
            if let Ok(Some(ptt_txt)) = self
                .ws_hub
                .fetch_ptt_text(rid, self.ws_ack_timeout.min(Duration::from_secs(4)))
                .await
            {
                let clean = ptt_txt.trim();
                if !clean.is_empty() {
                    if let Some(ref mut s) = summary {
                        *s = s.replace("[语音]", &format!("[语音转写: {clean}]"));
                    }
                }
            }
        }

        // 为被引用的语音条补挂 [媒体#M... | QQ语音] 小牌牌（即便跨越服务重启也能调 inspect_media 听原声）
        if self.cfg.enable_video {
            if let (Some(rf), Some(vr)) = (quoted_record_file, self.vcp.video_relay()) {
                let mid = vr.registry().register(
                    scope,
                    MediaTarget::QqVoice {
                        message_id: rid.to_string(),
                        file: Some(rf),
                    },
                    now_ts,
                );
                if let Some(ref mut s) = summary {
                    let new_badge = format!("[媒体#{mid} | QQ语音]");
                    if let Some(old_mid) = extract_media_id_token(s) {
                        let old_badge = format!("[媒体#{old_mid} | QQ语音]");
                        if s.contains(&old_badge) {
                            *s = s.replace(&old_badge, &new_badge);
                        } else if !s.contains("[媒体#M") {
                            s.push_str(&format!(" {new_badge}"));
                        }
                    } else {
                        s.push_str(&format!(" {new_badge}"));
                    }
                }
            }
        }

        ResolvedQuote {
            summary,
            images,
            is_reply_to_bot,
        }
    }

    /// 零网络延迟立即登记已知 BV 号与 QQ 原生视频小牌牌（确保入站顺序先于任何慢外部 HTTP 请求，修复 P0-9 乱序）。
    pub(super) fn register_inbound_media_immediate(
        &self,
        msg: &mut NormalizedMessage,
        now_ts: i64,
    ) -> Option<(BiliRef, Option<String>)> {
        if !self.cfg.enable_video {
            return None;
        }
        let vr = self.vcp.video_relay()?;
        let scope = msg.session_key();
        let mut badges: Vec<String> = Vec::new();
        let mut bili_pending: Option<(BiliRef, Option<String>)> = None;

        if let Some(bref) = extract_bili_ref(&msg.text) {
            match &bref {
                BiliRef::Bvid { bvid, page } => {
                    let target = MediaTarget::Bilibili {
                        bvid: bvid.clone(),
                        page: *page,
                        meta: None,
                    };
                    let media_id = vr.registry().register(&scope, target, now_ts);
                    let page_str = page
                        .filter(|&p| p > 1)
                        .map(|p| format!(" P{p}"))
                        .unwrap_or_default();
                    let placeholder = format!("[媒体#{media_id} | B站视频 {bvid}{page_str}]");
                    badges.push(placeholder.clone());
                    bili_pending = Some((bref, Some(placeholder)));
                }
                BiliRef::ShortUrl(_) => {
                    bili_pending = Some((bref, None));
                }
            }
        }

        if let Some(vid) = msg.media.iter().find(|m| m.kind == MediaKind::Video) {
            let target = MediaTarget::QqVideo {
                url: vid.url.clone(),
                file: vid.file.clone(),
            };
            let media_id = vr.registry().register(&scope, target, now_ts);
            info!(
                msg_id = %msg.platform_message_id,
                media_id = %media_id,
                has_url = vid.url.is_some(),
                "已登记 QQ 原生视频小牌牌"
            );
            badges.push(format!("[媒体#{media_id} | QQ视频]"));
        }

        if let Some(rec) = msg.media.iter().find(|m| m.kind == MediaKind::Record) {
            let target = MediaTarget::QqVoice {
                message_id: msg.platform_message_id.clone(),
                file: rec.file.clone(),
            };
            let media_id = vr.registry().register(&scope, target, now_ts);
            badges.push(format!("[媒体#{media_id} | QQ语音]"));
        }

        if !badges.is_empty() {
            let joined = badges.join(" ");
            if msg.text.trim().is_empty() {
                msg.text = joined;
            } else {
                msg.text = format!("{} {joined}", msg.text.trim());
            }
        }
        bili_pending
    }

    /// 在消息已经安全落入群缓冲与 SQLite 之后，再做 0 成本 B 站元数据富化并原地更新缓冲与落库内容。
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn enrich_bili_meta_after_buffer(
        &self,
        msg: &mut NormalizedMessage,
        bili_pending: Option<(BiliRef, Option<String>)>,
        quoted_summary: Option<&str>,
        resolved_at_others: &[String],
        msg_images: &[MediaAttachment],
        has_voice_record: bool,
        now_ts: i64,
    ) {
        let Some((bref, placeholder_badge)) = bili_pending else {
            return;
        };
        let Some(vr) = self.vcp.video_relay() else {
            return;
        };
        let scope = msg.session_key();
        let meta = tokio::time::timeout(
            Duration::from_millis(2800),
            vr.resolve_bili_meta(&bref, now_ts),
        )
        .await
        .ok()
        .flatten();
        let Some(m) = meta else {
            return;
        };

        let target = MediaTarget::Bilibili {
            bvid: m.bvid.clone(),
            page: Some(m.page),
            meta: Some(m.clone()),
        };
        let media_id = vr.registry().register(&scope, target, now_ts);
        let rich_badge = m.format_inline_badge(&media_id);
        info!(
            msg_id = %msg.platform_message_id,
            media_id = %media_id,
            bvid = %m.bvid,
            dur_secs = m.duration_secs,
            "已 0 成本富化并原地回填 B 站视频小牌牌"
        );

        if let Some(old_badge) = placeholder_badge {
            if msg.text.contains(&old_badge) {
                msg.text = msg.text.replace(&old_badge, &rich_badge);
            } else {
                msg.text = format!("{} {rich_badge}", msg.text.trim());
            }
        } else if msg.text.trim().is_empty() {
            msg.text = rich_badge;
        } else {
            msg.text = format!("{} {rich_badge}", msg.text.trim());
        }

        if let Some(gid) = msg.group_id.as_deref() {
            let base_label = build_media_label(&msg.text, msg_images, has_voice_record);
            let updated_buf_label =
                attach_thread_markers(&base_label, quoted_summary, resolved_at_others);
            if !updated_buf_label.is_empty() {
                self.buffer
                    .update_entry_content(gid, &msg.platform_message_id, updated_buf_label.clone());
                let _ = self.store.update_group_recent_message_content(
                    gid,
                    &msg.platform_message_id,
                    &updated_buf_label,
                );
            }
        }
    }

    /// 群友先发纯图、紧接着发不带 `@` 的纯文本呼唤同行 Bot 时：
    /// 仅当同发信人 20 秒内发过未消费真图或有待发纯图槽位时，撤回待发纯图并标记 `sender_at_other` 刹停在途晒图回复，
    /// 不影响普通聊天里吃瓜吐槽同行 Bot 的正常走读空气流程。
    pub(super) fn maybe_withdraw_photo_for_plain_peer_call(
        &self,
        msg: &NormalizedMessage,
        step_ts: i64,
    ) {
        let Some(gid) = msg.group_id.as_deref() else {
            return;
        };
        if msg.text.trim().is_empty() || msg.media.iter().any(|m| !m.is_sticker) {
            return;
        }
        let dyn_peer_names = self.resolve_dyn_peer_names(&msg.session_key());
        if !super::heuristics::contains_peer_bot_alias(
            &msg.text.to_ascii_lowercase(),
            &dyn_peer_names,
        ) {
            return;
        }
        let mut withdrew = false;
        if let Some(prev) = self.drain_pending_random_photo_jev_for_sender(msg) {
            let _ = self.store.update_state(
                &prev.latest_msg.dedup_key,
                "filtered",
                Some("withdrawn_by_plain_peer_call"),
                step_ts,
            );
            withdrew = true;
        }
        if let Some(prev) = self.drain_pending_random_photo_batch_for_sender(msg) {
            let _ = self.store.update_state(
                &prev.latest_msg.dedup_key,
                "filtered",
                Some("withdrawn_by_plain_peer_call"),
                step_ts,
            );
            withdrew = true;
        }
        let ref_ts = if msg.timestamp > 0 { msg.timestamp } else { step_ts };
        let has_recent_photo = !self
            .buffer
            .recent_sender_images(gid, &msg.sender_id, ref_ts, 20, true)
            .1
            .is_empty();
        if withdrew || has_recent_photo {
            self.buffer
                .mark_sender_at_other(gid, &msg.sender_id, msg.timestamp.max(step_ts));
        }
    }
}
