use super::{ToolCallOutput, ToolExecutionContext};
use crate::models::VcpUsage;
use crate::web_search::normalize_url_for_allowlist;
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::warn;

#[derive(Debug, Deserialize)]
struct WebSearchArgs {
    query: String,
    #[serde(default)]
    time_range: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ReadWebpageArgs {
    url: String,
    #[serde(default)]
    focus: Option<String>,
}

pub(super) fn web_search_schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "web_search",
            "description": "使用真实 Google（默认并发 Google News 实时快讯）实时联网核实新闻、赛果、发售日、版本数据、冷门热梗或科技动态。搜词原则：1) 未点名具体对象时用中性开放词，绝不把旧记忆猜的答案塞进搜索框；2) 2~4 个最精简核心词，核实官宣/发售日/跳票时别堆砌“官宣/发售日/完整年份”等修饰词（留“作品或主体 + 关键日期或数字”即可），查国内疑似删帖突发可加“视频/X/辟谣”；3) 中文首轮未搜到最新一手消息时，无论是否国产作品，次轮直接改搜英文原名 + 核心词抓外媒/Steam/X 首发索引；4) 查生僻热梗时英文双引号仅框 2~3 字核心词根；5) 查今日/突发快讯传 time_range=day，查近期电竞/体育赛果须核对当届年份、举办地与赛段并传 time_range=day 或 week，切忌错引往届旧赛果。",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "精准简洁的 3~5 个核心实词（严禁堆砌长句）"
                    },
                    "time_range": {
                        "type": "string",
                        "enum": ["any", "day", "week", "month", "year"],
                        "description": "今日/突发快讯传 day，近一周 week，近一月 month，近一年榜单/评测 year，不限 any"
                    }
                },
                "required": ["query"]
            }
        }
    })
}

pub(super) fn read_webpage_schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "read_webpage",
            "description": "精读刚通过 web_search 搜出来的开放网页或近期群聊/私聊里贴出的公网链接。仅在摘要被截断或需核对具体数值/原文时调用；传 focus 关键词可直取核心段落与表格。避开强登录墙或跨境受限站点（知乎/小红书/微博/抖音/NGA/头条/X/Reddit），B 站视频链接请改调 inspect_media；严禁编造未出现过的 URL。",
            "parameters": {
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "必须完整复制 web_search 返回或上下文中真实出现过的 http/https URL"
                    },
                    "focus": {
                        "type": "string",
                        "description": "可选焦点关键词（空格分隔），长网页自动围绕焦点提取段落与表格"
                    }
                },
                "required": ["url"]
            }
        }
    })
}

pub(super) async fn execute_web_search(
    call_id: String,
    raw_args: &str,
    ctx: &ToolExecutionContext<'_>,
) -> ToolCallOutput {
    let args: WebSearchArgs = match serde_json::from_str(raw_args) {
        Ok(a) => a,
        Err(err) => {
            warn!(error = %err, "web_search 工具参数 JSON 解析失败");
            return ToolCallOutput {
                call_id,
                content: "（web_search 参数格式错误：请传入合法 JSON，如 {\"query\":\"核心词\",\"time_range\":\"week\"}）".to_string(),
                discovered_urls: Vec::new(),
                relay_usage: VcpUsage::default(),
            };
        }
    };
    let query = args.query.trim();
    if query.is_empty() {
        return ToolCallOutput {
            call_id,
            content: "（搜索词为空，请提供 3~5 个有效关键词）".to_string(),
            discovered_urls: Vec::new(),
            relay_usage: VcpUsage::default(),
        };
    }
    let Some(ws) = ctx.web_search else {
        return ToolCallOutput {
            call_id,
            content: "（外部联网搜索引擎未启用）".to_string(),
            discovered_urls: Vec::new(),
            relay_usage: VcpUsage::default(),
        };
    };

    // 所有中英文查询统一以 Serper (/search + /news 并发) 为主力，Tavily 仅作故障/空结果兜底，
    // 杜绝英文突发快讯次轮被抢跑到滞后索引。
    match ws.search(query, args.time_range.as_deref(), false).await {
        Ok(out) => ToolCallOutput {
            call_id,
            content: out.formatted_text,
            discovered_urls: out.urls,
            relay_usage: VcpUsage::default(),
        },
        Err(err) => {
            warn!(query = query, error = %err, "web_search 执行失败");
            ToolCallOutput {
                call_id,
                content: format!("（联网搜索失败：{err}；请换更简短的中性词或英文一手关键词重试，若无法查证请如实告知）"),
                discovered_urls: Vec::new(),
                relay_usage: VcpUsage::default(),
            }
        }
    }
}

pub(super) async fn execute_read_webpage(
    call_id: String,
    raw_args: &str,
    ctx: &ToolExecutionContext<'_>,
) -> ToolCallOutput {
    let args: ReadWebpageArgs = match serde_json::from_str(raw_args) {
        Ok(a) => a,
        Err(err) => {
            warn!(error = %err, "read_webpage 工具参数 JSON 解析失败");
            return ToolCallOutput {
                call_id,
                content: "（read_webpage 参数格式错误：请传入合法 JSON，如 {\"url\":\"https://...\",\"focus\":\"关键词\"}）".to_string(),
                discovered_urls: Vec::new(),
                relay_usage: VcpUsage::default(),
            };
        }
    };
    let url = args.url.trim();
    if url.is_empty() {
        return ToolCallOutput {
            call_id,
            content: "（网页 URL 为空，请提供完整 http/https 链接）".to_string(),
            discovered_urls: Vec::new(),
            relay_usage: VcpUsage::default(),
        };
    }

    // 明确是 B 站视频页时短路引导改调 inspect_media（保留 b23.tv 给非视频专栏/动态/番剧可读，避免工具死锁）
    let lower_url = url.to_ascii_lowercase();
    if lower_url.contains("bilibili.com/video/") {
        return ToolCallOutput {
            call_id,
            content: "（这是 B 站视频链接，不能用 read_webpage 抓取网页正文！请改调 inspect_media 传入上下文里的 [媒体#M...] 编号或 BV 号直接听看音画内容）".to_string(),
            discovered_urls: Vec::new(),
            relay_usage: VcpUsage::default(),
        };
    }

    let norm = normalize_url_for_allowlist(url);
    if norm.is_empty() || !ctx.allowed_fetch_urls.contains(&norm) {
        warn!(url = url, "拦截未在搜索结果或上下文中出现过的 read_webpage URL");
        return ToolCallOutput {
            call_id,
            content: "（安全护栏拦截：该 URL 未在本轮搜索结果或近期聊天上下文中出现过，禁止自行猜测拼造链接！请先调用 web_search 获取真实 URL 后再精读）".to_string(),
            discovered_urls: Vec::new(),
            relay_usage: VcpUsage::default(),
        };
    }

    let Some(ws) = ctx.web_search else {
        return ToolCallOutput {
            call_id,
            content: "（网页精读服务未启用）".to_string(),
            discovered_urls: Vec::new(),
            relay_usage: VcpUsage::default(),
        };
    };

    match ws.fetch_webpage(url, args.focus.as_deref()).await {
        Ok(out) => ToolCallOutput {
            call_id,
            content: format!("【网页正文精读（来源：{}，共 {} 字）】\n{}", out.provider, out.chars, out.formatted_text),
            discovered_urls: Vec::new(),
            relay_usage: VcpUsage::default(),
        },
        Err(err) => {
            warn!(url = url, error = %err, "read_webpage 网页精读失败");
            let msg = if lower_url.contains("b23.tv/") && !err.contains("inspect_media") {
                format!(
                    "（b23.tv 短链精读失败：{err}。若是 B 站视频短链请改调 inspect_media 传入上下文里的 [媒体#M...] 编号或 BV 号；若是动态/专栏请改用 web_search 搜标题关键词，切勿凭空脑补！）"
                )
            } else {
                format!(
                    "（网页精读失败：{err}。若是登录墙/反爬页面，请改用 web_search 搜索该页面标题或核心关键词找公开摘要，切勿凭空脑补原文！）"
                )
            };
            ToolCallOutput {
                call_id,
                content: msg,
                discovered_urls: Vec::new(),
                relay_usage: VcpUsage::default(),
            }
        }
    }
}
