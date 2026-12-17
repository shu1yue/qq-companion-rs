use super::protocol::{ChatMessage, ContentPart, ImageUrlDetail, MessageContent};
use super::SemanticRouteHint;
use crate::config::CacheMode;
use crate::media::ResolvedImage;
use crate::models::{NormalizedMessage, TriggerKind};
use crate::util::local_fixed_offset;
use chrono::Utc;

/// 兜底剥离提示词开头的动态时间占位行（避免自定义角色卡误把 `{{VarTimeNow}}` 写在开头炸碎 KV 前缀缓存）
pub(super) fn strip_leading_time_placeholder(raw: &str) -> String {
    let mut lines: Vec<&str> = raw.lines().collect();
    while let Some(first) = lines.first() {
        let t = first.trim();
        if t.is_empty() || (t.contains("{{VarTimeNow}}") && t.len() <= 64) {
            lines.remove(0);
        } else {
            break;
        }
    }
    lines.join("\n").replace("{{VarTimeNow}}", "").trim().to_string()
}

pub(super) fn format_local_now(tz_offset_hours: i32) -> String {
    let offset = local_fixed_offset(tz_offset_hours);
    Utc::now()
        .with_timezone(&offset)
        .format("%Y年%m月%d日 %H:%M")
        .to_string()
}

/// 百炼主脑主动提问/点名/私聊看图单图最大像素上限（1920x1080 ≈ 2.07MP，保证小字/胸牌/截图细节清晰）
const DASHSCOPE_MAIN_IMAGE_MAX_PIXELS: u32 = 2_073_600;
/// 群聊随缘未点名晒图（GroupRandom）最大像素上限（~1MP，看梗图/战绩无损且每张省 ~1000+ 不可缓存视觉 Token）
const DASHSCOPE_RANDOM_IMAGE_MAX_PIXELS: u32 = 1_003_520;

fn build_user_content(
    mut txt: String,
    images: &[ResolvedImage],
    is_dashscope: bool,
    max_pixels: u32,
) -> MessageContent {
    if images.is_empty() {
        MessageContent::Text(txt)
    } else {
        if images.len() >= 2 {
            let labels: Vec<String> = images
                .iter()
                .enumerate()
                .map(|(i, img)| match img.label.as_deref().filter(|s| !s.trim().is_empty()) {
                    Some(lbl) => format!("[图#{} {lbl}]", i + 1),
                    None => format!("[图#{}]", i + 1),
                })
                .collect();
            txt.push_str(&format!(
                "\n【本轮附带 {} 张图片（按顺序对应 reverse_image_search 的 image_index）：{}】",
                images.len(),
                labels.join("；")
            ));
        } else if let Some(lbl) = images[0].label.as_deref().filter(|s| !s.trim().is_empty()) {
            txt.push_str(&format!("\n【附带图片：[图#1 {lbl}]】"));
        }
        let mut parts = Vec::with_capacity(images.len() + 1);
        parts.push(ContentPart::text(txt));
        for img in images {
            parts.push(ContentPart::ImageUrl {
                image_url: ImageUrlDetail {
                    url: img.data_uri.clone(),
                },
                max_pixels: is_dashscope.then_some(max_pixels),
            });
        }
        MessageContent::Parts(parts)
    }
}

fn format_video_section(relayed_video_notes: Option<&str>) -> String {
    relayed_video_notes
        .map(|v| {
            let header = if v.contains("前置拉取失败") || v.contains("分析失败") {
                "【附带视频拉取状态（本次未能读取视频音画内容，仅限基于已知标题/简介自然回复，严禁编造未看过的画面或对白）】"
            } else if v.contains("纯音轨听记") || v.contains("仅元数据") {
                "【附带视频速记（仅含下方标明的音频或元数据信息，请自然聊看法，绝不提及“速记/副驾/Omni/转写”等后台词，也绝不编造未看到的纯视觉画面细节）】"
            } else {
                "【附带视频音画速记（你已看过/听过下方视频内容，请像亲眼看过视频的老群友一样自然聊看法，绝不要提及“速记/副驾/Omni/转写”等后台词；遇到二创/鬼畜/音效替换视频，未在速记中明确听出原话时严禁脑补经典台词硬套）】"
            };
            format!("\n\n{header}\n{v}")
        })
        .unwrap_or_default()
}

fn format_optional_section(block: Option<&str>) -> String {
    block
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|m| format!("\n\n{m}"))
        .unwrap_or_default()
}

fn format_repeat_ending_hint(tail: Option<String>, in_window: bool) -> String {
    let where_hint = if in_window { "在热窗里" } else { "" };
    tail.map(|t| {
        format!(
            "\n【句尾防复读提醒】：你刚{where_hint}连续以「{t}」收尾，这句顺其自然换种收口或直接短句落地，别再重复同一句尾。"
        )
    })
    .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_private_messages(
    private_system_prompt: &str,
    effective_text: &str,
    images: &[ResolvedImage],
    is_dashscope: bool,
    cache_mode: CacheMode,
    now_str: &str,
    target_model: &str,
    quoted_message_summary: Option<&str>,
    layer1_memory_block: Option<&str>,
    layer1_episodes_block: Option<&str>,
    dynamic_memory_block: Option<&str>,
    relayed_video_notes: Option<&str>,
    private_history: &[(String, String)],
    route_hint: Option<&SemanticRouteHint>,
) -> Vec<ChatMessage> {
    let layer1a_section = format_optional_section(layer1_memory_block);
    let layer1b_section = format_optional_section(layer1_episodes_block);
    let dynamic_memory_section = format_optional_section(dynamic_memory_block);
    let video_section = format_video_section(relayed_video_notes);

    // Layer 0 (私聊静态人设) + Layer 1a (稳定档案/核心笔记) + Layer 1b (近期阶段胶囊)
    let sys_static = strip_leading_time_placeholder(private_system_prompt);
    let use_explicit_5m = is_dashscope && cache_mode == CacheMode::Explicit;
    let use_explicit_1h = is_dashscope && cache_mode == CacheMode::Explicit1h;
    let mut msgs = Vec::with_capacity(private_history.len() + 2);
    if use_explicit_1h {
        // 1h 显式缓存只焊在极稳定的静态人设 + 常驻档案（Layer 1a），胶囊与滚动历史不付 2x 重写费
        let mut parts = vec![ContentPart::cached_text_1h(format!(
            "{sys_static}{layer1a_section}"
        ))];
        if !layer1b_section.is_empty() {
            parts.push(ContentPart::text(layer1b_section));
        }
        msgs.push(ChatMessage::with_content("system", MessageContent::Parts(parts)));
    } else if use_explicit_5m {
        // 断点 1：将静态人设 + 冻结记忆合为稳定大块（确保轻松过百炼 1024-token 缓存门槛）
        msgs.push(ChatMessage::with_content(
            "system",
            MessageContent::Parts(vec![ContentPart::cached_text(format!(
                "{sys_static}{layer1a_section}{layer1b_section}"
            ))]),
        ));
    } else {
        msgs.push(ChatMessage::text(
            "system",
            format!("{sys_static}{layer1a_section}{layer1b_section}"),
        ));
    }

    // Layer 2: 分块 Append-only 私聊近期历史（16 -> 28 满裁回 16；5m 显式模式挂断点 2，1h 模式走普通块免每轮 2x 写费）
    let hist_last_idx = private_history.len().saturating_sub(1);
    for (idx, (role, content)) in private_history.iter().enumerate() {
        if use_explicit_5m && idx == hist_last_idx {
            msgs.push(ChatMessage::with_content(
                role.clone(),
                MessageContent::Parts(vec![ContentPart::cached_text(content.clone())]),
            ));
        } else {
            msgs.push(ChatMessage::text(role.clone(), content.clone()));
        }
    }

    // Layer 3: 动态尾挂区（当前时间、关键词召回记忆/归档事件、视频速记、隐藏梗雷达）
    let clean_priv_text = if effective_text.trim().is_empty() && !images.is_empty() {
        "（发来了一张图片）".to_string()
    } else {
        effective_text.to_string()
    };
    let model_suffix = if target_model.trim().is_empty() {
        String::new()
    } else {
        format!("（当前底层模型：{}）", target_model.trim())
    };
    let mut dynamic_header = format!("【当前北京时间】{now_str}{model_suffix}");
    if let Some(q) = quoted_message_summary.map(str::trim).filter(|s| !s.is_empty()) {
        dynamic_header.push_str(&format!("\n【对方本条引用的历史消息】：[{q}]"));
    }
    if !dynamic_memory_section.is_empty() {
        dynamic_header.push_str(&dynamic_memory_section);
    }
    if !video_section.is_empty() {
        dynamic_header.push_str(&video_section);
    }
    let recent_priv_self: Vec<&str> = private_history
        .iter()
        .filter(|(r, _)| r == "assistant")
        .map(|(_, c)| c.as_str())
        .collect();
    dynamic_header.push_str(&format_repeat_ending_hint(
        detect_repeated_reply_ending(&recent_priv_self),
        false,
    ));
    if route_hint.map(|h| h.suspected_hidden_meme).unwrap_or(false) {
        dynamic_header.push_str("\n\n【疑似隐含网络梗/谐音/双关提醒】：对方这句话疑似藏着网络热梗、谐音梗、二次元黑话或暗喻双关，切勿按字面意思硬读硬解！拿不准含义时直接调用 web_search 结合语境搜“核心词 什么梗”，实在查不到就坦荡问对方。");
    }
    let final_user_text = format!("{dynamic_header}\n\n{clean_priv_text}");
    msgs.push(ChatMessage::with_content(
        "user",
        build_user_content(
            final_user_text,
            images,
            is_dashscope,
            DASHSCOPE_MAIN_IMAGE_MAX_PIXELS,
        ),
    ));
    msgs
}

fn is_context_entry_header(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 11
        && b[0] == b'['
        && b[3] == b':'
        && b[6] == b':'
        && b[9] == b']'
        && b[10] == b' '
        && [1, 2, 4, 5, 7, 8]
            .into_iter()
            .all(|i| b[i].is_ascii_digit() || b[i] == b'-')
}

/// 将 Append-only 分块群聊热窗拆成「字节级冻结前半截 + 活尾巴」：
/// - 按消息时间戳头 `[HH:MM:SS] ` 锚定条数边界，杜绝把多行/合并转发消息拦腰劈成两半；
/// - 切点固定在 `window_min - 1`（或跨过半步长后固定在 `window_min + half_stride - 1`），
///   在子周期内前半截一字不动，拼接 `format!("{prefix}\n{tail}")` 与原 `ctx` 100% 字节等价。
pub(super) fn split_group_context_for_cache(
    ctx: &str,
    window_min: usize,
    window_max: usize,
) -> Option<(&str, &str)> {
    if window_min < 2 || ctx.is_empty() {
        return None;
    }
    let use_header_anchors = is_context_entry_header(ctx);
    let nl_positions: Vec<usize> = ctx
        .match_indices('\n')
        .filter_map(|(i, _)| {
            if !use_header_anchors || is_context_entry_header(&ctx[i + 1..]) {
                Some(i)
            } else {
                None
            }
        })
        .collect();
    let total_entries = nl_positions.len() + 1;
    if total_entries < window_min {
        return None;
    }
    let half_stride = window_max.saturating_sub(window_min) / 2;
    let split_entries = if half_stride >= 4 && total_entries >= window_min + half_stride {
        window_min + half_stride - 1
    } else {
        window_min - 1
    };
    let nl_idx = *nl_positions.get(split_entries.checked_sub(1)?)?;
    Some((&ctx[..nl_idx], &ctx[nl_idx + 1..]))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_group_messages(
    group_system_prompt: &str,
    owner_qq: &str,
    msg: &NormalizedMessage,
    effective_text: &str,
    images: &[ResolvedImage],
    is_dashscope: bool,
    cache_mode: CacheMode,
    cache_layer1a_1h: bool,
    bp3_window: Option<(usize, usize)>,
    trigger: TriggerKind,
    now_str: &str,
    target_model: &str,
    group_context_block: Option<&str>,
    target_speaker_aliases: Option<&str>,
    target_speaker_history: Option<&str>,
    quoted_message_summary: Option<&str>,
    layer1_memory_block: Option<&str>,
    layer1_episodes_block: Option<&str>,
    dynamic_memory_block: Option<&str>,
    relayed_video_notes: Option<&str>,
    route_hint: Option<&SemanticRouteHint>,
) -> Vec<ChatMessage> {
    let layer1a_section = format_optional_section(layer1_memory_block);
    let layer1b_section = format_optional_section(layer1_episodes_block);
    let dynamic_memory_section = format_optional_section(dynamic_memory_block);
    let video_section = format_video_section(relayed_video_notes);

    let trigger_hint = build_group_trigger_hint(msg, trigger, route_hint);
    let ctx = group_context_block.unwrap_or("（暂无近期群聊上下文）");
    let quote_line = match quoted_message_summary {
        Some(q) => format!("\n引用目标：[{q}]"),
        None => String::new(),
    };
    let speaker_history_block = match target_speaker_history
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(h) => format!(
            "\n该发言人刚刚自己说过的几句原话（务必逐字通读断句与主语，绝不漏字、绝不把旁人说的话安到他头上）：\n{h}"
        ),
        None => String::new(),
    };
    let is_owner = !owner_qq.is_empty() && msg.sender_id == owner_qq;
    let is_optional_chime = matches!(
        trigger,
        TriggerKind::GroupFollowUp | TriggerKind::GroupRandom
    );
    let speaker_section_title = if is_optional_chime {
        "【本轮观察到的最新发言人（仅在决定开口时回应他，严禁缝合旁人话题；若没必要接话直接只回复 <NO_REPLY>）】"
    } else {
        "【本轮唯一需要回应的目标发言人（严禁把其他群友聊的无关话题/价格/数字缝合进来！）】"
    };
    let speaker_identity_note =
        build_speaker_identity_note(target_speaker_aliases, is_owner, is_optional_chime);

    // Layer 0 -> Layer 1a -> Layer 1b -> Layer 2 -> Layer 3 严格分层前缀缓存布局：
    // - Layer 0：纯静态角色卡（跨群共享，explicit_1h 下挂 1h 滚动缓存断点 1）
    // - Layer 1a：稳定群友档案 + 核心群梗（仅提炼改动时才变，explicit_1h 下挂 1h 滚动缓存断点 2，绝不被胶囊折叠打碎）
    // - Layer 1b：近期阶段记忆胶囊（随热窗裁切递增）
    // - Layer 2：Append-only 分块热窗 {ctx}
    // - Layer 3：动态尾挂区（关键词召回记忆/归档事件、视频速记、当前时间、触发原因、目标发言人）
    let sys_static = strip_leading_time_placeholder(group_system_prompt);
    let layer2_header = "\n\n【近期群聊上下文（注意群里常有多拨人同时各聊各的，看清每行的发言人、[回复 ...] 与 [对 @... 说]）】\n";
    let layer2_ctx = format!("{layer2_header}{ctx}");
    let model_line = if target_model.trim().is_empty() {
        String::new()
    } else {
        format!("\n当前底层模型：{}", target_model.trim())
    };
    let repeat_ending_line =
        format_repeat_ending_hint(detect_repeated_group_self_ending(ctx), true);
    let layer3_dynamic = format!(
        "{dynamic_memory_section}{video_section}\n\n【本轮现场时间与触发原因】\n当前北京时间：{now_str}{model_line}\n触发说明：{trigger_hint}{repeat_ending_line}\n\n{speaker_section_title}\n发言人：{}(QQ:{}){speaker_identity_note}{quote_line}{speaker_history_block}",
        msg.sender_name, msg.sender_id
    );

    let system_msg = if is_dashscope && cache_mode == CacheMode::Explicit1h {
        let mut parts = vec![ContentPart::cached_text_1h(sys_static)];
        if cache_layer1a_1h && !layer1a_section.is_empty() {
            parts.push(ContentPart::cached_text_1h(layer1a_section));
            if let Some((frozen_ctx, tail_ctx)) = bp3_window
                .and_then(|(wmin, wmax)| split_group_context_for_cache(ctx, wmin, wmax))
            {
                // BP3(5m)：1h 温热期内缓存 Layer 1b 胶囊 + 热窗冻结前半截，仅交 1.25x 写费、命中 0.5 折
                parts.push(ContentPart::cached_text_5m(format!(
                    "{layer1b_section}{layer2_header}{frozen_ctx}"
                )));
                let tail_block = if tail_ctx.is_empty() {
                    layer3_dynamic
                } else {
                    format!("\n{tail_ctx}{layer3_dynamic}")
                };
                parts.push(ContentPart::text(tail_block));
            } else {
                parts.push(ContentPart::text(format!(
                    "{layer1b_section}{layer2_ctx}{layer3_dynamic}"
                )));
            }
        } else {
            // 冷群仅白嫖跨群共享的 Layer 0 (1h)，跳过本群 Layer 1a 1h 写费，免得几小时才聊一次白交 2x 写费
            parts.push(ContentPart::text(format!(
                "{layer1a_section}{layer1b_section}{layer2_ctx}{layer3_dynamic}"
            )));
        }
        ChatMessage::with_content("system", MessageContent::Parts(parts))
    } else if is_dashscope && cache_mode == CacheMode::Explicit {
        let mut parts = vec![ContentPart::cached_text(sys_static)];
        let layer1_combined = format!("{layer1a_section}{layer1b_section}");
        if !layer1_combined.is_empty() {
            parts.push(ContentPart::cached_text(layer1_combined));
        }
        parts.push(ContentPart::text(format!("{layer2_ctx}{layer3_dynamic}")));
        ChatMessage::with_content("system", MessageContent::Parts(parts))
    } else {
        ChatMessage::text(
            "system",
            format!("{sys_static}{layer1a_section}{layer1b_section}{layer2_ctx}{layer3_dynamic}"),
        )
    };

    let raw_user_body = if effective_text.trim().is_empty() {
        if !images.is_empty() {
            "（发来了一张图片）".to_string()
        } else {
            "（发来了一条消息）".to_string()
        }
    } else {
        effective_text.to_string()
    };
    let clean_user_text = format!("[{}]: {}", msg.sender_name, raw_user_body);
    let img_max_pixels = if trigger == TriggerKind::GroupRandom {
        DASHSCOPE_RANDOM_IMAGE_MAX_PIXELS
    } else {
        DASHSCOPE_MAIN_IMAGE_MAX_PIXELS
    };
    vec![
        system_msg,
        ChatMessage::with_content(
            "user",
            build_user_content(clean_user_text, images, is_dashscope, img_max_pixels),
        ),
    ]
}

fn build_group_trigger_hint(
    msg: &NormalizedMessage,
    trigger: TriggerKind,
    route_hint: Option<&SemanticRouteHint>,
) -> String {
    let mut trigger_hint = match trigger {
        TriggerKind::GroupMention => {
            if msg.mention_bot {
                "对方正在明确 @ 你或点名找你，直接自然回应（即使句中同时提到另一位群友，也是在直接问你）；闲聊打趣只回 1 短句，正经求助或查证再展开，没人问方案别主动说教。"
            } else {
                "对方正在引用回复或口头提到你。若只是旁人第三人称随口聊起你而非真找你说话，直接只回 <NO_REPLY>；否则自然回应，闲聊只回 1 短句，正经求助或查证再展开。"
            }
        }
        TriggerKind::GroupFollowUp => {
            "你刚才在群里说过话（非必答）：对方转向别人、泛泛吐槽没在找你、话题收尾或别的 AI 已接话就直接只回 <NO_REPLY>；确实在追问你时再自然接话，闲聊只回 1 短句，没人求助别主动给建议。"
        }
        TriggerKind::GroupRandom => {
            "你当前在旁听群聊（非必答）：没有自然接话点或涉及无唯一答案的现实争议直接只回 <NO_REPLY>；想插一嘴就随口回 1 短句（绝不换行写第二段，没人求助时绝不主动给建议或搜排障教程）。"
        }
        TriggerKind::PrivateChat => "",
    }
    .to_string();

    if route_hint.map(|h| h.value_risk_neutral_mode).unwrap_or(false) {
        trigger_hint.push_str("\n【高争议价值议题 · 客观中立核查模式】：当前话题在不同价值观的人群间存在明显立场分歧。请务必先核全多方公开信息（切忌仅凭单边摘要或截图下定论），仅用平和中立的大白话简明陈述「已核实的客观事实」与「不同视角的主要观点」，严禁情绪煽动、群体贴标签、居高临下当道德判官或写长篇辩论小作文跟群友争输赢，把价值判断权留给群友自己。");
    }
    if route_hint.map(|h| h.replying_to_peer_bot).unwrap_or(false) {
        trigger_hint.push_str("\n【同行 AI 单轮接梗提醒】：这条消息来自群里的其他 AI 伙伴。你最多顺嘴幽默补刀或拆台这一句就见好就收（控制在 1 句以内），严禁向对方反问、严禁开启双人辩论或拉长互动！");
    }
    if route_hint.map(|h| h.suspected_hidden_meme).unwrap_or(false) {
        trigger_hint.push_str("\n【疑似隐含网络梗/谐音/双关提醒】：这条消息疑似藏着网络热梗、谐音梗、二次元/游戏黑话或反讽暗喻，严禁按字面意思硬读或一本正经硬解！先核对记忆里的群黑话；拿不准含义时直接调用 web_search 结合群聊圈层搜“核心词 什么梗”，实在查不到就大大方方问群友或直接 <NO_REPLY>，绝不张冠李戴。");
    }
    if trigger == TriggerKind::GroupRandom
        && route_hint
            .and_then(|h| h.jev_prob_to_bot)
            .map(|p| p < 0.35)
            .unwrap_or(true)
    {
        trigger_hint.push_str("\n【主语指向提醒】：这条消息大概率不是在对你说话，而是发言人在对前文另一位群友或群里其他 Bot 说话，句中的“你”多半指前文群友或其他 Bot 而非你本人！看清前文对象再决定是否旁观补一嘴，绝不要自作多情把别人的锅往自己身上揽。");
    } else if trigger == TriggerKind::GroupFollowUp
        && route_hint.map(|h| h.followup_is_bystander).unwrap_or(false)
    {
        trigger_hint.push_str("\n【主语指向提醒】：这条消息的发言人并不是刚才和你对话的人！请先核对近期群聊上下文里他原本在跟哪位群友或哪个 Bot 说话，绝不要把别人对其他群友或别的 Bot 说的“你”往自己身上揽；如果拿不准是不是在找你，果断只回复 <NO_REPLY>！");
    }
    trigger_hint
}

fn build_speaker_identity_note(
    target_speaker_aliases: Option<&str>,
    is_owner: bool,
    is_optional_chime: bool,
) -> String {
    match (
        target_speaker_aliases
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        is_owner,
        is_optional_chime,
    ) {
        (Some(aliases), true, true) => format!(
            "（本群外号：{aliases}；熟人本人，自然搭话即可不必每句刻意喊名字，严禁喊“号主”；是否接话与所有群友一视同仁，没必要开口照样果断 <NO_REPLY>）"
        ),
        (None, true, true) => "（熟人本人，自然搭话即可不必每句刻意喊名字，严禁喊“号主”；是否接话与所有群友一视同仁，没必要开口照样果断 <NO_REPLY>）".to_string(),
        (Some(aliases), true, false) => format!(
            "（本群外号：{aliases}；熟人本人，自然聊即可不必每句开头贴名字，严禁喊“号主”）"
        ),
        (None, true, false) => "（熟人本人，自然聊即可不必每句开头贴名字，严禁喊“号主”）".to_string(),
        (Some(aliases), false, _) => format!("（本群外号：{aliases}）"),
        (None, false, _) => String::new(),
    }
}

/// 从群聊热窗文本中逆序提取自身近期发言，检测是否存在句尾自激重复（不依赖硬编码口癖词表）。
fn detect_repeated_group_self_ending(ctx: &str) -> Option<String> {
    let mut entries: Vec<String> = Vec::new();
    let mut cur_is_self = false;
    for line in ctx.lines() {
        if is_context_entry_header(line) {
            if let Some((_, body)) = line[11..].split_once("(我): ") {
                entries.push(body.to_string());
                cur_is_self = true;
            } else {
                cur_is_self = false;
            }
        } else if cur_is_self {
            if let Some(last) = entries.last_mut() {
                last.push('\n');
                last.push_str(line);
            }
        }
    }
    let refs: Vec<&str> = entries.iter().map(String::as_str).collect();
    detect_repeated_reply_ending(&refs)
}

/// 通用句尾自激刹车检测（Layer 3 动态提示用）：
/// - 检查最近 3 条有效自身发言，剥离句末标点后：
///   1) 若最新 1 条的末尾 2 字在近 3 条中出现 >= 2 次（如连滑“哈哈”“是吧”），返回该 2 字尾词；
///   2) 否则若最新连续 2 条的末尾 1 个中文字符相同（如连用“咯”“呀”“呢”），返回该单字。
fn detect_repeated_reply_ending(recent_replies: &[&str]) -> Option<String> {
    let valid: Vec<Vec<char>> = recent_replies
        .iter()
        .rev()
        .filter(|s| !s.contains("[折叠详细回复]"))
        .filter_map(|s| {
            let trimmed = s.trim().trim_end_matches(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '!' | '！' | '?' | '？' | '。' | '.' | ',' | '，' | '~' | '～' | '…' | ')'
                            | '）' | ']' | '】' | '"' | '”' | '\'' | '’'
                    )
            });
            let chars: Vec<char> = trimmed.chars().collect();
            (chars.len() >= 3).then_some(chars)
        })
        .take(3)
        .collect();
    if valid.len() < 2 {
        return None;
    }
    let tail2 = |chars: &[char]| -> Option<String> {
        if chars.len() < 4 {
            return None;
        }
        let pair = &chars[chars.len() - 2..];
        if pair.iter().all(|c| !c.is_ascii_digit() && c.is_alphanumeric()) {
            Some(pair.iter().collect())
        } else {
            None
        }
    };
    if let Some(latest2) = tail2(&valid[0]) {
        let count = valid
            .iter()
            .filter(|c| tail2(c).as_deref() == Some(latest2.as_str()))
            .count();
        if count >= 2 {
            return Some(latest2);
        }
    }
    let tail1 = |chars: &[char]| -> Option<char> {
        let ch = *chars.last()?;
        (!ch.is_ascii() && ch.is_alphabetic()).then_some(ch)
    };
    if let (Some(c0), Some(c1)) = (tail1(&valid[0]), tail1(&valid[1])) {
        if c0 == c1 {
            return Some(c0.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{
        detect_repeated_group_self_ending, detect_repeated_reply_ending, format_video_section,
        split_group_context_for_cache,
    };

    #[test]
    fn split_group_context_for_cache_stays_byte_identical_across_sub_strides() {
        let mk = |n: usize| {
            (1..=n)
                .map(|i| format!("[18:00:{i:02}] 群友{i}(QQ:2000{i}): 消息内容第{i}条"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(split_group_context_for_cache(&mk(39), 40, 80).is_none());

        // 40..=59 行：前缀必须锁死在前 39 行（字节级一字不变），且拼接 100% 无损还原
        let base_40 = split_group_context_for_cache(&mk(40), 40, 80).unwrap().0.to_string();
        assert_eq!(base_40.lines().count(), 39);
        for n in 40..=59 {
            let full = mk(n);
            let (prefix, tail) = split_group_context_for_cache(&full, 40, 80).unwrap();
            assert_eq!(prefix, base_40, "n={n} 时前 39 行冻结前缀必须一字不变");
            assert_eq!(format!("{prefix}\n{tail}"), full);
        }

        // 60..=80 行：半步长跃迁后前缀锁死在前 59 行，拼接 100% 无损还原
        let base_60 = split_group_context_for_cache(&mk(60), 40, 80).unwrap().0.to_string();
        assert_eq!(base_60.lines().count(), 59);
        for n in 60..=80 {
            let full = mk(n);
            let (prefix, tail) = split_group_context_for_cache(&full, 40, 80).unwrap();
            assert_eq!(prefix, base_60, "n={n} 时前 59 行冻结前缀必须一字不变");
            assert_eq!(format!("{prefix}\n{tail}"), full);
        }
    }

    #[test]
    fn split_group_context_for_cache_never_splits_inside_multiline_entry() {
        let mut entries: Vec<String> = (1..=38)
            .map(|i| format!("[18:00:{i:02}] 群友{i}(QQ:2000{i}): 单行消息{i}"))
            .collect();
        entries.push("[18:00:39] 群友39(QQ:200039): 第一行\n第二行续写\n第三行结尾".to_string());
        entries.push("[18:00:40] 群友40(QQ:200040): 最后一条".to_string());
        let full = entries.join("\n");
        let (prefix, tail) = split_group_context_for_cache(&full, 40, 80).unwrap();
        assert!(
            prefix.ends_with("第三行结尾"),
            "多行消息必须完整留在前缀或尾巴，绝不拦腰劈断: {prefix}"
        );
        assert_eq!(tail, "[18:00:40] 群友40(QQ:200040): 最后一条");
        assert_eq!(format!("{prefix}\n{tail}"), full);
    }

    #[test]
    fn format_video_section_distinguishes_failed_audio_and_full_modes() {
        let failed = format_video_section(Some("（该视频音画前置拉取失败：超时）"));
        assert!(failed.contains("未能读取视频音画内容"));
        assert!(!failed.contains("看过/听过"));

        let audio = format_video_section(Some("【B站视频 BV1xx（M1）· 长视频纯音轨听记】\n内容"));
        assert!(audio.contains("音频或元数据信息"));
        assert!(!audio.contains("看过/听过"));

        let full = format_video_section(Some("【B站视频 BV1xx（M1）· 完整音画速记】\n内容"));
        assert!(full.contains("你已看过/听过下方视频内容"));
    }

    #[test]
    fn detect_repeated_group_self_ending_breaks_echo_without_false_positives() {
        let ctx_echo = "\
[19:06:00] 群友A(QQ:20001): 看看这挡把
[19:06:05] 小星(我): 四个挡位一根管子，这挡把是装饰件吧哈哈
[19:16:00] 群友B(QQ:20002): 看看这张图
[19:16:10] 小星(我): 这改图也太离谱了是吧哈哈
[20:05:00] 小星(我): 把长大的自己当一辈子的对手，这文案有点犯规啊
[20:08:00] 小星(我): 购物车清单都与时俱进上了哈哈";
        assert_eq!(
            detect_repeated_group_self_ending(ctx_echo).as_deref(),
            Some("哈哈")
        );

        let ctx_recovered = "\
[19:06:05] 小星(我): 这挡把是装饰件吧哈哈
[19:16:10] 小星(我): 这改图也太离谱了是吧哈哈
[20:05:00] 小星(我): 这文案有点犯规啊";
        assert_eq!(detect_repeated_group_self_ending(ctx_recovered), None);

        let ctx_others_only = "\
[19:06:00] 群友A(QQ:20001): 笑死我了哈哈
[19:06:05] 群友B(QQ:20002): 确实离谱哈哈
[19:07:00] 小星(我): 确实挺离谱的哈哈";
        assert_eq!(detect_repeated_group_self_ending(ctx_others_only), None);

        assert_eq!(
            detect_repeated_reply_ending(&["这波算你过关咯！", "那我就先撤咯"]).as_deref(),
            Some("咯")
        );
        assert_eq!(
            detect_repeated_reply_ending(&["今天晚饭吃拉面", "明天去逛书店"]),
            None
        );
    }
}
