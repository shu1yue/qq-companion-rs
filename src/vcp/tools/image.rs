use super::{ToolCallOutput, ToolExecutionContext};
use crate::models::VcpUsage;
use serde_json::{json, Value};
use tracing::warn;

pub(super) fn reverse_image_search_schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "reverse_image_search",
            "description": "使用 Google Lens 对本轮附带的图片做以图搜图，用于识别确实需要确认出处或身份的人物、电竞选手、动漫/游戏角色、社区二创、影视游戏截图或商品款式。仅在对方明确追问出处、或图中有关键角色/梗必须核实才能准确回应时按需调用；普通闲聊看图能直接聊的直接聊，看不清又非必答时可直接 <NO_REPLY>，不必每张图都搜。",
            "parameters": {
                "type": "object",
                "properties": {
                    "image_index": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "要搜图的图片序号（从 1 开始，对应本轮附带的第 1 张、第 2 张图，默认 1）"
                    },
                    "lang": {
                        "type": "string",
                        "enum": ["zh-cn", "en", "ja"],
                        "description": "期望优先返回的语言：中文圈/电竞/国服选 zh-cn（默认），海外人物选 en，日系番剧/画师/Galgame 选 ja"
                    }
                }
            }
        }
    })
}

pub(super) async fn execute_reverse_image_search(
    call_id: String,
    raw_args: &str,
    ctx: &ToolExecutionContext<'_>,
) -> ToolCallOutput {
    let args: Value = match serde_json::from_str(raw_args) {
        Ok(v) => v,
        Err(_) => json!({}),
    };
    let req_idx = args
        .get("image_index")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(1)
        .max(1);
    let lang = args.get("lang").and_then(|v| v.as_str()).unwrap_or("zh-cn");

    if ctx.images.is_empty() {
        return ToolCallOutput {
            call_id,
            content: "（本轮消息没有附带图片，无法执行以图搜图；请改用 web_search 或直接回复）"
                .to_string(),
            discovered_urls: Vec::new(),
            relay_usage: VcpUsage::default(),
        };
    }

    let zero_idx = req_idx - 1;
    let Some(img) = ctx.images.get(zero_idx) else {
        return ToolCallOutput {
            call_id,
            content: format!(
                "（本轮仅附带 {} 张图片，image_index={} 超出范围，请传 1..={}）",
                ctx.images.len(),
                req_idx,
                ctx.images.len()
            ),
            discovered_urls: Vec::new(),
            relay_usage: VcpUsage::default(),
        };
    };

    let Some(source_url) = img.source_url.as_deref().filter(|u| !u.trim().is_empty()) else {
        return ToolCallOutput {
            call_id,
            content: "（这张图片为纯本地内存流，没有可供 Google Lens 访问的外链；请仅据画面可见细节作答，认不出人名就直说脸盲，不要硬猜）".to_string(),
            discovered_urls: Vec::new(),
            relay_usage: VcpUsage::default(),
        };
    };

    let Some(search_client) = ctx.web_search else {
        return ToolCallOutput {
            call_id,
            content: "（当前未启用联网搜图客户端，请仅据画面本身回答）".to_string(),
            discovered_urls: Vec::new(),
            relay_usage: VcpUsage::default(),
        };
    };

    match search_client
        .reverse_image_search(source_url, Some(lang))
        .await
    {
        Ok(out) => ToolCallOutput {
            call_id,
            content: out.formatted_text,
            discovered_urls: out.urls,
            relay_usage: VcpUsage::default(),
        },
        Err(err) => {
            warn!(image_index = req_idx, error = %err, "reverse_image_search 以图搜图失败");
            ToolCallOutput {
                call_id,
                content: format!(
                    "（本次以图搜图暂不可用：{err}；如认不出图中人物/角色请直说脸盲或仅评画面，切忌顺着前文人名瞎猜）"
                ),
                discovered_urls: Vec::new(),
                relay_usage: VcpUsage::default(),
            }
        }
    }
}
