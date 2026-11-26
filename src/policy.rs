use crate::config::BridgeConfig;
use crate::models::{MediaKind, NormalizedMessage, Scene};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterDecision {
    /// 直接忽略，不进入冷却、不抽样、不调模型
    Ignore(&'static str),
    /// 放行并进入后续路由判定
    Allow {
        /// 是否属于强触发（私聊、明确 `@` 或口头提及机器人）
        direct_trigger: bool,
        /// 是否具备参与随机插话的资格（文本达标、带图/视频/合并转发卡片）
        eligible_for_random: bool,
        /// 保温期内是否具备跟进资格（非纯无意义标点/数字噪点）
        eligible_for_followup: bool,
    },
}

/// 纯确定性规则预过滤（本地 0ms 执行，零 Token 消耗）
pub fn evaluate_pre_filter(
    msg: &NormalizedMessage,
    cfg: &BridgeConfig,
    now_ts: i64,
) -> FilterDecision {
    // 1. 永远拦截机器人自身回环
    if msg.sender_id == cfg.bot_qq {
        return FilterDecision::Ignore("self_message");
    }

    // 2. 拦截防互刷黑名单机器人
    if cfg.blocked_bot_qq.contains(&msg.sender_id) {
        return FilterDecision::Ignore("blocked_bot");
    }

    // 3. 强鉴权：私聊仅限 OWNER_QQ，群聊仅限 ALLOWED_GROUP_IDS 白名单
    match msg.scene {
        Scene::Private => {
            if msg.sender_id != cfg.owner_qq {
                return FilterDecision::Ignore("private_non_owner");
            }
        }
        Scene::Group => {
            let gid = msg.group_id.as_deref().unwrap_or("");
            if !cfg.allowed_group_ids.contains(gid) {
                return FilterDecision::Ignore("group_not_whitelisted");
            }
        }
    }

    // 4. 断线重连积压旧消息 TTL 过滤
    if cfg.message_ttl_seconds > 0 && msg.timestamp > 0 {
        let age = now_ts - msg.timestamp;
        if age > cfg.message_ttl_seconds {
            return FilterDecision::Ignore("stale_message_ttl");
        }
    }

    // 5. 多模态阶段开关与不支持消息类型检查
    let has_enabled_image =
        cfg.enable_image && msg.media.iter().any(|m| m.kind == MediaKind::Image);
    let has_enabled_real_image = cfg.enable_image
        && msg
            .media
            .iter()
            .any(|m| m.kind == MediaKind::Image && !m.is_sticker);
    let has_enabled_record =
        cfg.enable_asr && msg.media.iter().any(|m| m.kind == MediaKind::Record);
    let has_enabled_video =
        cfg.enable_video && msg.media.iter().any(|m| m.kind == MediaKind::Video);
    let has_enabled_forward = msg.media.iter().any(|m| m.kind == MediaKind::Forward);
    let has_any_enabled_media =
        has_enabled_image || has_enabled_record || has_enabled_video || has_enabled_forward;

    if msg.text.is_empty() && !has_any_enabled_media && !msg.mention_bot {
        if !msg.media.is_empty() || msg.has_non_text_segment {
            return FilterDecision::Ignore("unsupported_media_in_current_stage");
        }
        return FilterDecision::Ignore("empty_message");
    }

    // 6. 场景触发资格判定
    match msg.scene {
        Scene::Private => FilterDecision::Allow {
            direct_trigger: true,
            eligible_for_random: false,
            eligible_for_followup: true,
        },
        Scene::Group => {
            let direct_trigger = msg.mention_bot || msg.name_matched;
            let text_chars = msg.text.chars().count();
            let has_bili_link = crate::video::extract_bili_ref(&msg.text).is_some();
            let not_noise = !is_trivial_noise(&msg.text);
            let eligible_for_random = !direct_trigger
                && ((text_chars >= cfg.min_random_text_chars && not_noise)
                    || has_enabled_record
                    || (cfg.enable_video && has_bili_link));
            let eligible_for_followup = not_noise
                || has_enabled_real_image
                || has_enabled_record
                || has_enabled_video
                || has_enabled_forward;
            FilterDecision::Allow {
                direct_trigger,
                eligible_for_random,
                eligible_for_followup,
            }
        }
    }
}

fn is_trivial_noise(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_punctuation() || "。，！？、～~…·".contains(c))
    {
        return true;
    }
    matches!(
        trimmed,
        "1" | "11" | "111" | "+1" | "？" | "?" | "。" | "..." | "草" | "哈" | "嗯" | "哦"
    )
}
