mod image;
mod image_gen;
mod media;
mod web;

use crate::config::BridgeConfig;
use crate::media::ResolvedImage;
use crate::models::{GeneratedImageAttachment, TriggerKind, VcpUsage};
use crate::net::SafeHttpClient;
use crate::store::Store;
use crate::util::truncate_chars;
use crate::vcp::protocol::ChatMessage;
use crate::video::VideoRelayClient;
use crate::web_search::{normalize_url_for_allowlist, WebSearchClient};
use crate::ws::WsHub;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;

/// 单轮工具调用总返回字符天花板，防止多工具并发输出把上下文撑爆到 40k+ tokens。
const MAX_TOOL_OUTPUT_CHARS_PER_ROUND: usize = 5500;

pub(super) struct ToolCallOutput {
    pub(super) call_id: String,
    pub(super) content: String,
    pub(super) discovered_urls: Vec<String>,
    pub(super) relay_usage: VcpUsage,
}

impl ToolCallOutput {
    pub(super) fn text(call_id: String, content: impl Into<String>) -> Self {
        Self {
            call_id,
            content: content.into(),
            discovered_urls: Vec::new(),
            relay_usage: VcpUsage::default(),
        }
    }
}

pub(super) struct ToolExecutionContext<'a> {
    pub(super) cfg: &'a BridgeConfig,
    pub(super) api_http: Option<&'a SafeHttpClient>,
    pub(super) web_search: Option<&'a WebSearchClient>,
    pub(super) video_relay: Option<&'a VideoRelayClient>,
    pub(super) store: Option<&'a Store>,
    pub(super) ws_hub: Option<&'a WsHub>,
    pub(super) sender_id: &'a str,
    pub(super) scope: &'a str,
    pub(super) trigger: TriggerKind,
    pub(super) now_ts: i64,
    pub(super) allowed_fetch_urls: &'a HashSet<String>,
    pub(super) quoted_summary: Option<&'a str>,
    pub(super) group_context_block: Option<&'a str>,
    pub(super) private_history: &'a [(String, String)],
    pub(super) images: &'a [ResolvedImage],
    pub(super) image_gen_used: &'a AtomicBool,
    pub(super) generated_images: &'a Mutex<Vec<GeneratedImageAttachment>>,
}

/// 统一插件化工具注册表：
/// 1) 同一配置下永远以**恒定顺序、恒定集合**返回 `schemas()`，彻底保护 DashScope KV Prefix Cache 不被不同触发类型击穿；
/// 2) 以后新增能力只需在 `src/vcp/tools/` 新建模块并在此处注册，无需散改多处核心循环。
pub(super) struct ToolRegistry {
    has_web_search: bool,
    has_web_fetch: bool,
    has_inspect_media: bool,
    has_reverse_image_search: bool,
    has_image_gen: bool,
}

impl ToolRegistry {
    pub(super) fn from_clients(
        cfg: &BridgeConfig,
        web_search: Option<&WebSearchClient>,
        video_relay: Option<&VideoRelayClient>,
    ) -> Self {
        let has_web_search = cfg.enable_web_search && web_search.is_some();
        let has_web_fetch = has_web_search && cfg.enable_web_fetch;
        let has_inspect_media = cfg.enable_video && video_relay.is_some();
        let has_reverse_image_search = has_web_search
            && cfg.enable_image
            && web_search.is_some_and(|w| w.supports_reverse_image_search());
        let has_image_gen = cfg.enable_image_gen
            && !cfg.image_gen_endpoint.trim().is_empty()
            && !cfg.image_gen_model.trim().is_empty();
        Self {
            has_web_search,
            has_web_fetch,
            has_inspect_media,
            has_reverse_image_search,
            has_image_gen,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        !self.has_web_search
            && !self.has_web_fetch
            && !self.has_inspect_media
            && !self.has_reverse_image_search
            && !self.has_image_gen
    }

    pub(super) fn has_web_search(&self) -> bool {
        self.has_web_search
    }

    pub(super) fn has_inspect_media(&self) -> bool {
        self.has_inspect_media
    }

    pub(super) fn has_reverse_image_search(&self) -> bool {
        self.has_reverse_image_search
    }

    pub(super) fn has_image_gen(&self) -> bool {
        self.has_image_gen
    }

    /// 严格按固定顺序生成 OpenAI Function Calling 工具定义列表（跨触发类型一字不变，保 KV Cache）
    pub(super) fn schemas(&self) -> Vec<Value> {
        let mut defs = Vec::with_capacity(5);
        if self.has_web_search {
            defs.push(web::web_search_schema());
        }
        if self.has_web_fetch {
            defs.push(web::read_webpage_schema());
        }
        if self.has_inspect_media {
            defs.push(media::inspect_media_schema());
        }
        if self.has_reverse_image_search {
            defs.push(image::reverse_image_search_schema());
        }
        if self.has_image_gen {
            defs.push(image_gen::generate_image_schema());
        }
        defs
    }

    /// 执行单个工具调用（带严格 JSON 参数校验，绝不把畸形原始 JSON 当作搜索词/URL 执行）
    pub(super) async fn execute(
        &self,
        call_id: String,
        name: &str,
        raw_args: &str,
        ctx: &ToolExecutionContext<'_>,
    ) -> ToolCallOutput {
        match name {
            "web_search" if self.has_web_search => {
                web::execute_web_search(call_id, raw_args, ctx).await
            }
            "read_webpage" if self.has_web_fetch => {
                web::execute_read_webpage(call_id, raw_args, ctx).await
            }
            "inspect_media" if self.has_inspect_media => {
                media::execute_inspect_media(call_id, raw_args, ctx).await
            }
            "reverse_image_search" if self.has_reverse_image_search => {
                image::execute_reverse_image_search(call_id, raw_args, ctx).await
            }
            "generate_image" if self.has_image_gen => {
                image_gen::execute_generate_image(call_id, raw_args, ctx).await
            }
            other => ToolCallOutput::text(
                call_id,
                format!("（未知或未启用的工具：{other}，请直接基于已有线索回答）"),
            ),
        }
    }
}

/// 限制本轮全部工具结果合并后的总字符数，采用水位线公平分配：短输出（如被拒槽提示）保留全文，
/// 将剩余预算全部分摊给真正超长的结果，杜绝单轮大结果叠加把上下文推高到 40k+。
pub(super) fn apply_round_output_budget(outputs: &mut [ToolCallOutput]) {
    let lengths: Vec<usize> = outputs.iter().map(|o| o.content.chars().count()).collect();
    let total_chars: usize = lengths.iter().sum();
    if total_chars <= MAX_TOOL_OUTPUT_CHARS_PER_ROUND || outputs.is_empty() {
        return;
    }
    let mut remaining_budget = MAX_TOOL_OUTPUT_CHARS_PER_ROUND;
    let mut settled = vec![false; outputs.len()];
    let mut cap_limit = MAX_TOOL_OUTPUT_CHARS_PER_ROUND;
    loop {
        let active_cnt = settled.iter().filter(|&&done| !done).count();
        if active_cnt == 0 {
            break;
        }
        let fair_share = remaining_budget / active_cnt;
        let mut settled_any = false;
        for (idx, &len) in lengths.iter().enumerate() {
            if !settled[idx] && len <= fair_share {
                settled[idx] = true;
                remaining_budget = remaining_budget.saturating_sub(len);
                settled_any = true;
            }
        }
        if !settled_any {
            cap_limit = fair_share.max(1200);
            break;
        }
    }
    for (idx, out) in outputs.iter_mut().enumerate() {
        if !settled[idx] && lengths[idx] > cap_limit {
            out.content = format!(
                "{}\n[已按本轮工具总输出预算截断]",
                truncate_chars(&out.content, cap_limit)
            );
        }
    }
}

pub(super) fn collect_allowlist_urls(target: &mut HashSet<String>, urls: &[String]) {
    for u in urls {
        let norm = normalize_url_for_allowlist(u);
        if !norm.is_empty() {
            target.insert(norm);
        }
    }
}

pub(super) fn append_round_tool_results(
    messages: &mut Vec<ChatMessage>,
    allowed_fetch_urls: &mut HashSet<String>,
    total_usage: &mut VcpUsage,
    outputs: Vec<ToolCallOutput>,
    is_last_tool_round: bool,
    has_image_gen_unused: bool,
    cache_last_tool_5m: bool,
) {
    let last_idx = outputs.len().saturating_sub(1);
    for (idx, mut out) in outputs.into_iter().enumerate() {
        if !out.relay_usage.is_empty() {
            total_usage.add_assign(&out.relay_usage);
        }
        collect_allowlist_urls(allowed_fetch_urls, &out.discovered_urls);
        if is_last_tool_round && idx == last_idx {
            out.content.push_str(
                "\n\n【系统硬性提示：本轮工具调用额度已全部用完，接下来将关闭所有搜索、查梗、读网页与点播工具。请立即整合上方已查到的全部线索直接给出完整、利落的最终答复；严禁输出“再确认下/稍等我继续查/我去核对一下”等未完成过渡语！】",
            );
            if has_image_gen_unused {
                out.content.push_str(
                    "\n【生图防幻觉硬红线：本轮尚未调用 generate_image 且未产生任何图片；若对方要求你画图但查资料已占满轮次，严禁假装已经画好或发图，请坦诚说明已查清设定、让对方再发一句即可直接动笔出图！】",
                );
            }
        }
        if cache_last_tool_5m && idx == last_idx {
            messages.push(ChatMessage::tool_result_cached_5m(out.call_id, out.content));
        } else {
            messages.push(ChatMessage::tool_result(out.call_id, out.content));
        }
    }
}
