use super::{ToolCallOutput, ToolExecutionContext};
use crate::models::{TriggerKind, VcpUsage};
use crate::normalizer::extract_record_file_from_onebot_msg;
use crate::video::{extract_bili_ref, BiliRef, MediaTarget, VideoRelayClient};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use tracing::warn;

#[derive(Debug, Deserialize)]
struct InspectMediaArgs {
    media_id: String,
    #[serde(default)]
    focus: Option<String>,
}

pub(super) fn inspect_media_schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "inspect_media",
            "description": "统一音画点播与原声听辨工具：查看上下文中带有 [媒体#M...] 编号的 B 站短/长视频、QQ 原生视频，以及听取 QQ 语音条原声（听歌识曲、外语歌词、乐器旋律、语气情绪或 QQ 文字转写乱码/空白复核）。需要看清画面、听清台词或听歌识曲时传入 media_id（如 \"M1\" 或 BV 号），严禁仅凭标题或乱码转写硬猜；若动态上下文已附带音画速记则无需重复调用。",
            "parameters": {
                "type": "object",
                "properties": {
                    "media_id": {
                        "type": "string",
                        "description": "上下文中 [媒体#M...] 的小牌牌编号（如 \"M1\"）或 B 站 BV 号"
                    },
                    "focus": {
                        "type": "string",
                        "description": "可选：特别关心的问题、看点或听辨重点（如“辨认歌名与原唱”）"
                    }
                },
                "required": ["media_id"]
            }
        }
    })
}

pub(super) async fn execute_inspect_media(
    call_id: String,
    raw_args: &str,
    ctx: &ToolExecutionContext<'_>,
) -> ToolCallOutput {
    let args: InspectMediaArgs = match serde_json::from_str(raw_args) {
        Ok(a) => a,
        Err(err) => {
            warn!(error = %err, "inspect_media 工具参数 JSON 解析失败");
            return ToolCallOutput {
                call_id,
                content: "（inspect_media 参数格式错误：请传入合法 JSON，如 {\"media_id\":\"M1\",\"focus\":\"关注点\"}）".to_string(),
                discovered_urls: Vec::new(),
                relay_usage: VcpUsage::default(),
            };
        }
    };
    let media_id = args.media_id.trim();
    if media_id.is_empty() {
        return ToolCallOutput {
            call_id,
            content: "（media_id 为空，请提供上下文里的媒体编号如 M1 或 B 站 BV 号）".to_string(),
            discovered_urls: Vec::new(),
            relay_usage: VcpUsage::default(),
        };
    }

    // GroupRandom 模式下保持工具 schema 不变以保 KV Cache，但在执行层软限控，避免随机水群随手点播历史大视频烧额度
    if ctx.trigger == TriggerKind::GroupRandom {
        return ToolCallOutput {
            call_id,
            content: "（当前为群聊随缘旁听插嘴模式，不主动点播历史视频流；请仅基于已有元数据/上下文简短自然接话或直接输出 <NO_REPLY>）".to_string(),
            discovered_urls: Vec::new(),
            relay_usage: VcpUsage::default(),
        };
    }

    let Some(vr) = ctx.video_relay else {
        return ToolCallOutput {
            call_id,
            content: "（视频音画桥接服务未启用）".to_string(),
            discovered_urls: Vec::new(),
            relay_usage: VcpUsage::default(),
        };
    };

    if let Some(reg) = vr.registry().find(ctx.scope, media_id) {
        if let MediaTarget::QqVoice { message_id, file } = reg.target {
            return execute_qq_voice_inspect(
                call_id,
                &reg.media_id,
                &message_id,
                file.as_deref(),
                args.focus.as_deref(),
                vr,
                ctx,
            )
            .await;
        }
    } else if let Some((clean_id, recovered_msg_id)) =
        recover_qq_voice_msg_id(ctx.scope, media_id, ctx.store)
    {
        return execute_qq_voice_inspect(
            call_id,
            &clean_id,
            &recovered_msg_id,
            None,
            args.focus.as_deref(),
            vr,
            ctx,
        )
        .await;
    }

    let effective_ref = if vr.registry().find(ctx.scope, media_id).is_some() {
        media_id.to_string()
    } else if let Some(recovered) = recover_bili_ref_for_media_id(
        media_id,
        ctx.quoted_summary,
        ctx.group_context_block,
        ctx.private_history,
    ) {
        recovered
    } else {
        media_id.to_string()
    };

    match vr
        .inspect_media(
            ctx.scope,
            &effective_ref,
            args.focus.as_deref(),
            ctx.store,
            ctx.now_ts,
        )
        .await
    {
        Ok(out) => ToolCallOutput {
            call_id,
            content: out.formatted_text,
            discovered_urls: Vec::new(),
            relay_usage: out.usage,
        },
        Err(err) => {
            warn!(media_id = media_id, error = %err, "inspect_media 点播失败");
            ToolCallOutput {
                call_id,
                content: format!("（无法查看该媒体：{err}；请仅基于已知信息回复，严禁编造未看过/听过的内容）"),
                discovered_urls: Vec::new(),
                relay_usage: VcpUsage::default(),
            }
        }
    }
}

async fn execute_qq_voice_inspect(
    call_id: String,
    media_id: &str,
    message_id: &str,
    file_hint: Option<&str>,
    focus: Option<&str>,
    vr: &VideoRelayClient,
    ctx: &ToolExecutionContext<'_>,
) -> ToolCallOutput {
    if let Some(cached) =
        vr.lookup_cached_qq_voice(media_id, message_id, focus, ctx.store, ctx.now_ts)
    {
        return ToolCallOutput {
            call_id,
            content: cached.formatted_text,
            discovered_urls: Vec::new(),
            relay_usage: cached.usage,
        };
    }
    let Some(ws_hub) = ctx.ws_hub else {
        return ToolCallOutput {
            call_id,
            content: "（当前未连接 OneBot 语音拉取通道，无法听取该条语音原声）".to_string(),
            discovered_urls: Vec::new(),
            relay_usage: VcpUsage::default(),
        };
    };
    let mut record_file = file_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    if record_file.is_none() && !message_id.trim().is_empty() {
        if let Ok(Some(data)) = ws_hub.get_msg(message_id, Duration::from_secs(4)).await {
            record_file = extract_record_file_from_onebot_msg(&data);
        }
    }
    let Some(rf) = record_file else {
        return ToolCallOutput {
            call_id,
            content: "（未能定位该条语音的原始文件，请直接坦诚说没听清，不要硬猜）".to_string(),
            discovered_urls: Vec::new(),
            relay_usage: VcpUsage::default(),
        };
    };
    let mp3_b64 = match ws_hub
        .get_record_base64(&rf, "mp3", Duration::from_secs(10))
        .await
    {
        Ok(Some(b64)) => b64,
        Ok(None) => {
            return ToolCallOutput {
                call_id,
                content: "（语音原声转码结果为空，可能已过期，请直接说这条语音听不到了）".to_string(),
                discovered_urls: Vec::new(),
                relay_usage: VcpUsage::default(),
            };
        }
        Err(err) => {
            warn!(media_id = media_id, msg_id = message_id, error = %err, "NapCat get_record 拉取语音原声失败");
            return ToolCallOutput {
                call_id,
                content: format!("（拉取语音原声失败：{err}；请直说没听清，不要瞎猜）"),
                discovered_urls: Vec::new(),
                relay_usage: VcpUsage::default(),
            };
        }
    };
    match vr
        .inspect_qq_voice_mp3(media_id, message_id, &mp3_b64, focus, ctx.store, ctx.now_ts)
        .await
    {
        Ok(out) => ToolCallOutput {
            call_id,
            content: out.formatted_text,
            discovered_urls: Vec::new(),
            relay_usage: out.usage,
        },
        Err(err) => {
            warn!(media_id = media_id, msg_id = message_id, error = %err, "QQ 语音原声 Omni 听辨失败");
            ToolCallOutput {
                call_id,
                content: format!("（语音原声听辨失败：{err}；请直说没听清，不要瞎猜）"),
                discovered_urls: Vec::new(),
                relay_usage: VcpUsage::default(),
            }
        }
    }
}

/// 服务重启后内存小牌牌清空时的精准恢复：
/// - 严格边界匹配 `媒体#M1` 后紧跟非数字字符（彻底修复 `M1` 误撞 `M10`/`M12` 的子串碰撞 Bug）；
/// - 同时扫描引用摘要、群聊上下文、以及私聊历史 `private_history`！
pub(super) fn recover_bili_ref_for_media_id(
    media_id: &str,
    quoted_summary: Option<&str>,
    group_context_block: Option<&str>,
    private_history: &[(String, String)],
) -> Option<String> {
    let clean = media_id
        .trim()
        .trim_matches(|c| matches!(c, '[' | ']' | '【' | '】' | ' '))
        .trim_start_matches("媒体#")
        .trim_start_matches('#');
    if clean.is_empty() || !clean.starts_with(['M', 'm']) {
        return None;
    }
    let needle = format!("媒体#{}", clean.to_ascii_uppercase());
    let mut blocks: Vec<&str> = Vec::new();
    if let Some(q) = quoted_summary {
        blocks.push(q);
    }
    if let Some(ctx) = group_context_block {
        blocks.push(ctx);
    }
    for (_, content) in private_history.iter().rev() {
        blocks.push(content.as_str());
    }

    for block in blocks {
        for line in block.lines().rev() {
            if let Some(after_tag) = find_exact_media_tag_end(line, &needle) {
                let tail = &line[after_tag..];
                let badge_slice = tail.find(']').map(|end| &tail[..end]).unwrap_or(tail);
                if let Some(bref) = extract_bili_ref(badge_slice) {
                    return Some(match bref {
                        BiliRef::Bvid { bvid, page } => {
                            let effective_page = page.or_else(|| extract_badge_page_num(badge_slice, &bvid));
                            match effective_page {
                                Some(p) if p > 1 => format!("{bvid}?p={p}"),
                                _ => bvid,
                            }
                        }
                        BiliRef::ShortUrl(u) => u,
                    });
                }
            }
        }
    }
    None
}

fn extract_badge_page_num(badge_slice: &str, bvid: &str) -> Option<u32> {
    let pos = badge_slice.find(bvid)?;
    let after = badge_slice[pos + bvid.len()..].trim_start();
    let rest = after.strip_prefix('P').or_else(|| after.strip_prefix('p'))?;
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    rest[..end].parse::<u32>().ok().filter(|&p| p > 1)
}

fn recover_qq_voice_msg_id(
    scope: &str,
    media_id: &str,
    store: Option<&crate::store::Store>,
) -> Option<(String, String)> {
    let gid = scope.strip_prefix("group_")?;
    let st = store?;
    let clean = media_id
        .trim()
        .trim_matches(|c| matches!(c, '[' | ']' | '【' | '】' | ' '))
        .trim_start_matches("媒体#")
        .trim_start_matches('#');
    if clean.is_empty() || !clean.starts_with(['M', 'm']) {
        return None;
    }
    let clean_upper = clean.to_ascii_uppercase();
    let needle = format!("媒体#{clean_upper}");
    let rows = st.load_group_recent_messages(gid, 150).ok()?;
    for row in rows.into_iter().rev() {
        if let Some(after_tag) = find_exact_media_tag_end(&row.content, &needle) {
            let tail = &row.content[after_tag..];
            let badge_slice = tail.find(']').map(|end| &tail[..end]).unwrap_or(tail);
            if badge_slice.contains("QQ语音") && !row.message_id.trim().is_empty() {
                return Some((clean_upper, row.message_id));
            }
        }
    }
    None
}

fn find_exact_media_tag_end(line: &str, needle_upper: &str) -> Option<usize> {
    let upper = line.to_ascii_uppercase();
    let bytes = upper.as_bytes();
    let mut pos = 0usize;
    while let Some(rel) = upper[pos..].find(needle_upper) {
        let end = pos + rel + needle_upper.len();
        let next_is_digit = bytes.get(end).is_some_and(|b| b.is_ascii_digit());
        if !next_is_digit {
            return Some(end);
        }
        pos = end;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_media_tag_does_not_collide_m1_with_m10() {
        let ctx = "[12:00:00] A: [媒体#M1 | B站视频 BV1AAA111111]\n[12:01:00] B: [媒体#M10 | B站视频 BV1BBB222222]";
        let got = recover_bili_ref_for_media_id("M1", None, Some(ctx), &[]);
        assert_eq!(got.as_deref(), Some("BV1AAA111111"));
        let got10 = recover_bili_ref_for_media_id("M10", None, Some(ctx), &[]);
        assert_eq!(got10.as_deref(), Some("BV1BBB222222"));
    }

    #[test]
    fn recovers_media_id_from_private_history() {
        let priv_hist = vec![(
            "user".to_string(),
            "[媒体#M2 | B站视频 BV1CCC333333] 帮我省流".to_string(),
        )];
        let got = recover_bili_ref_for_media_id("M2", None, None, &priv_hist);
        assert_eq!(got.as_deref(), Some("BV1CCC333333"));
    }

    #[test]
    fn recovers_exact_badge_when_two_media_items_share_one_line() {
        let line = "[12:00:00] A: [媒体#M1 | QQ视频] 和 [媒体#M2 | B站视频 BV1BBB222222]";
        assert_eq!(recover_bili_ref_for_media_id("M1", None, Some(line), &[]), None);
        assert_eq!(
            recover_bili_ref_for_media_id("M2", None, Some(line), &[]).as_deref(),
            Some("BV1BBB222222")
        );
    }

    #[test]
    fn v462_recovers_bili_multi_part_page_suffix() {
        let line = "[12:00:00] A: [媒体#M3 | B站视频 BV1AbCdEfGh1 P2] 看这集";
        assert_eq!(
            recover_bili_ref_for_media_id("M3", None, Some(line), &[]).as_deref(),
            Some("BV1AbCdEfGh1?p=2")
        );
    }
}
