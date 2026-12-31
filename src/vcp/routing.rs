use super::{is_dashscope_backend, SemanticRouteHint};
use crate::config::BridgeConfig;
use crate::media::ResolvedImage;
use crate::models::{Scene, TriggerKind};

pub(super) struct ChatRoutePlan<'a> {
    pub(super) base_url: &'a str,
    pub(super) api_key: &'a str,
    pub(super) target_model: String,
    pub(super) is_dashscope: bool,
    pub(super) ds_enable_think: bool,
    pub(super) ds_think_budget: Option<u32>,
    pub(super) ds_enable_web: bool,
    pub(super) ds_forced_search: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_chat_route<'a>(
    cfg: &'a BridgeConfig,
    scene: Scene,
    trigger: TriggerKind,
    effective_text: &str,
    images: &[ResolvedImage],
    has_video_notes: bool,
    route_hint: Option<&SemanticRouteHint>,
) -> ChatRoutePlan<'a> {
    let has_real_images = !images.is_empty() && images.iter().any(|img| !img.is_sticker);
    let has_direct_http_url =
        effective_text.contains("http://") || effective_text.contains("https://");
    let has_share_card = effective_text.contains("[分享卡片:");
    let has_link_or_card = has_direct_http_url || has_share_card;

    // 私聊彻底与群聊 casual 降级解耦，始终走私聊配置主脑；群聊支持 flagship / casual 双档混动
    let (base_url, api_key, target_model) = match scene {
        Scene::Private => (
            cfg.vcp_private_base_url.as_str(),
            cfg.vcp_private_api_key.as_str(),
            cfg.vcp_private_agent.clone(),
        ),
        Scene::Group => {
            let model = if let Some(use_max) = route_hint.and_then(|h| h.use_flagship_max) {
                let casual = cfg.vcp_group_casual_agent.trim();
                if casual.is_empty() {
                    cfg.vcp_group_agent.clone()
                } else if trigger == TriggerKind::GroupRandom {
                    casual.to_string()
                } else if use_max || has_real_images || has_link_or_card || has_video_notes {
                    cfg.vcp_group_agent.clone()
                } else {
                    casual.to_string()
                }
            } else {
                select_dashscope_group_model(
                    trigger,
                    effective_text,
                    has_real_images || has_video_notes,
                    &cfg.vcp_group_agent,
                    &cfg.vcp_group_casual_agent,
                )
            };
            (
                cfg.vcp_group_base_url.as_str(),
                cfg.vcp_group_api_key.as_str(),
                model,
            )
        }
    };

    let is_dashscope = is_dashscope_backend(base_url, &target_model);
    let deep_think = route_hint
        .and_then(|h| h.enable_thinking)
        .unwrap_or_else(|| should_enable_dashscope_thinking(scene, trigger, effective_text));
    let (ds_enable_think, ds_think_budget) = if deep_think {
        (true, Some(2048))
    } else if cfg.casual_thinking_budget > 0 {
        (true, Some(cfg.casual_thinking_budget))
    } else {
        (false, None)
    };

    let ds_enable_web = cfg.enable_web_search;

    // 关键优化：
    // 1) GroupRandom 永不强锁第 0 轮 web_search，避免未点名水群硬触发 2 轮工具调用；
    // 2) 当用户直接贴了 http(s) URL 时，放开 auto 让模型直接选 read_webpage / inspect_media，
    //    不再强制第 0 轮白跑一次 web_search；
    // 3) 已前置 Omni 听/看完视频时同样不强锁 web_search。
    let ds_forced_search = should_force_web_search(
        ds_enable_web,
        trigger,
        has_real_images,
        has_video_notes,
        has_direct_http_url,
        has_share_card,
        route_hint.and_then(|h| h.force_web_search).unwrap_or(false),
    );

    ChatRoutePlan {
        base_url,
        api_key,
        target_model,
        is_dashscope,
        ds_enable_think,
        ds_think_budget,
        ds_enable_web,
        ds_forced_search,
    }
}

/// DashScope Qwen 群聊智能混动分流：
/// - GroupRandom -> casual（若未配 casual 则与 flagship 统一，单模型吃满 KV Cache）；
/// - GroupMention / GroupFollowUp -> 原图、视频速记、深度思考、外链/卡片走 flagship，其余走 casual。
pub fn select_dashscope_group_model(
    trigger: TriggerKind,
    effective_text: &str,
    has_real_images: bool,
    pro_model: &str,
    casual_model: &str,
) -> String {
    let fallback_casual = if casual_model.trim().is_empty() {
        pro_model
    } else {
        casual_model.trim()
    };
    match trigger {
        TriggerKind::PrivateChat => pro_model.to_string(),
        TriggerKind::GroupRandom => fallback_casual.to_string(),
        TriggerKind::GroupMention | TriggerKind::GroupFollowUp => {
            let needs_thinking =
                should_enable_dashscope_thinking(Scene::Group, trigger, effective_text);
            let has_link_or_card = effective_text.contains("http://")
                || effective_text.contains("https://")
                || effective_text.contains("[分享卡片:");
            if has_real_images || needs_thinking || has_link_or_card {
                pro_model.to_string()
            } else {
                fallback_casual.to_string()
            }
        }
    }
}

pub(super) fn should_enable_dashscope_thinking(
    scene: Scene,
    trigger: TriggerKind,
    text: &str,
) -> bool {
    if scene == Scene::Group && trigger == TriggerKind::GroupRandom {
        return false;
    }
    let t = text.trim();
    let min_len = if scene == Scene::Group && trigger == TriggerKind::GroupFollowUp {
        60
    } else {
        36
    };
    if t.chars().count() >= min_len {
        return true;
    }
    const DEEP_HINTS: [&str; 17] = [
        "怎么选", "怎么修", "怎么办", "为什么", "建议", "方案", "对比", "区别", "推荐",
        "优缺点", "原理", "报错", "分析", "帮我", "总结", "选哪", "值不值",
    ];
    DEEP_HINTS.iter().any(|kw| t.contains(kw))
}

/// 按触发类型、是否开启生图与思考预算收敛最大工具轮次：
/// - `GroupRandom` 限 1 轮；
/// - `GroupFollowUp` 默认 1 轮（仅显式深度思考预算 2048 放行 2 轮），杜绝追聊出现 3 轮 60s 慢账单；
/// - `GroupMention` / `PrivateChat` 默认 3 轮，启用生图时放宽至 4 轮，避免“查完角色设定耗尽轮次导致空口交画”。
pub(super) fn resolve_max_tool_rounds(
    has_fc_tools: bool,
    has_image_gen: bool,
    trigger: TriggerKind,
    ds_think_budget: Option<u32>,
) -> usize {
    if !has_fc_tools {
        return 0;
    }
    match trigger {
        TriggerKind::GroupRandom => 1,
        TriggerKind::GroupFollowUp => {
            if ds_think_budget == Some(2048) {
                2
            } else {
                1
            }
        }
        TriggerKind::GroupMention | TriggerKind::PrivateChat => {
            if has_image_gen {
                4
            } else {
                3
            }
        }
    }
}

pub(super) fn should_force_web_search(
    ds_enable_web: bool,
    trigger: TriggerKind,
    has_real_images: bool,
    has_video_notes: bool,
    has_direct_http_url: bool,
    has_share_card: bool,
    hint_force: bool,
) -> bool {
    if !ds_enable_web || has_video_notes || has_direct_http_url {
        return false;
    }
    if trigger == TriggerKind::GroupRandom {
        // 仅当多模态晒图门禁对真实截图明确举牌需要辟谣/查证时放行强搜；日常文本冒泡永不强锁第 0 轮搜索
        return has_real_images && hint_force;
    }
    hint_force || has_share_card
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dashscope_autonomous_search_and_hybrid_routing() {
        assert_eq!(
            select_dashscope_group_model(
                TriggerKind::GroupMention,
                "多龙现在带几张含羞苞",
                false,
                "qwen4-max",
                "qwen3.7-plus"
            ),
            "qwen3.7-plus"
        );
        assert_eq!(
            select_dashscope_group_model(
                TriggerKind::GroupMention,
                "帮我对比一下RTX 5080和4090优缺点？",
                false,
                "qwen4-max",
                "qwen3.7-plus"
            ),
            "qwen4-max"
        );
        assert_eq!(
            select_dashscope_group_model(
                TriggerKind::GroupMention,
                "图上都是谁",
                true,
                "qwen4-max",
                "qwen3.7-plus"
            ),
            "qwen4-max"
        );
    }

    #[test]
    fn group_random_and_direct_url_do_not_force_web_search() {
        assert!(!should_force_web_search(
            true,
            TriggerKind::GroupRandom,
            false,
            false,
            false,
            false,
            true
        ));
        assert!(should_force_web_search(
            true,
            TriggerKind::GroupRandom,
            true,
            false,
            false,
            false,
            true
        ));
        assert!(!should_force_web_search(
            true,
            TriggerKind::GroupMention,
            false,
            false,
            true,
            false,
            true
        ));
        assert!(should_force_web_search(
            true,
            TriggerKind::GroupMention,
            false,
            false,
            false,
            false,
            true
        ));
    }

    #[test]
    fn followup_thinking_and_tool_round_caps() {
        let mid_chat = "这局打完感觉对面阵容后期有点顶不住，咱们下一把要不要换个打法试试看";
        assert!(mid_chat.chars().count() >= 30 && mid_chat.chars().count() < 60);
        assert!(!should_enable_dashscope_thinking(
            Scene::Group,
            TriggerKind::GroupFollowUp,
            mid_chat
        ));
        assert!(should_enable_dashscope_thinking(
            Scene::Group,
            TriggerKind::GroupFollowUp,
            "为什么这把后期打不过"
        ));
        let long_chat = "这局打完感觉对面阵容后期实在有点顶不住了，前面二十分钟明明经济领先不少，结果中路一波团没接住直接被反推掉了水晶，这把真离谱啊";
        assert!(long_chat.chars().count() >= 60);
        assert!(should_enable_dashscope_thinking(
            Scene::Group,
            TriggerKind::GroupFollowUp,
            long_chat
        ));
        assert_eq!(resolve_max_tool_rounds(false, true, TriggerKind::GroupMention, None), 0);
        assert_eq!(resolve_max_tool_rounds(true, true, TriggerKind::GroupRandom, Some(2048)), 1);
        assert_eq!(resolve_max_tool_rounds(true, true, TriggerKind::GroupFollowUp, Some(512)), 1);
        assert_eq!(resolve_max_tool_rounds(true, true, TriggerKind::GroupFollowUp, Some(2048)), 2);
        assert_eq!(resolve_max_tool_rounds(true, false, TriggerKind::GroupMention, Some(512)), 3);
        assert_eq!(resolve_max_tool_rounds(true, true, TriggerKind::GroupMention, Some(512)), 4);
        assert_eq!(resolve_max_tool_rounds(true, false, TriggerKind::PrivateChat, None), 3);
        assert_eq!(resolve_max_tool_rounds(true, true, TriggerKind::PrivateChat, None), 4);
    }
}
