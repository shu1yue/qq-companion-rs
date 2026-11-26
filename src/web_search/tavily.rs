use super::url_guard::extract_short_domain;
use super::WebSearchOutput;
use crate::net::{read_text_strict_limited, SafeHttpClient};
use crate::util::truncate_chars;
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Instant;

const TAVILY_JSON_MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct TavilyConfig {
    pub(super) api_key: String,
    pub(super) endpoint: String,
    pub(super) extract_endpoint: String,
}

#[derive(Debug, Deserialize)]
struct TavilyResponse {
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    results: Vec<TavilyResultItem>,
}

#[derive(Debug, Deserialize)]
struct TavilyResultItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    published_date: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TavilyExtractResponse {
    #[serde(default)]
    results: Vec<TavilyExtractItem>,
}

#[derive(Debug, Deserialize)]
struct TavilyExtractItem {
    #[serde(default)]
    raw_content: String,
}

pub(super) async fn call_tavily(
    http: &SafeHttpClient,
    cfg: &TavilyConfig,
    query: &str,
    time_range: Option<&str>,
) -> Result<WebSearchOutput, String> {
    let t0 = Instant::now();
    let mut body = json!({
        "api_key": cfg.api_key,
        "query": query,
        "search_depth": "basic",
        "max_results": 5,
        "include_answer": true
    });
    if let Some(tr) = map_tavily_time_range(time_range) {
        body["time_range"] = Value::String(tr.to_string());
    }
    let resp = http
        .post(&cfg.endpoint)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("Tavily 请求失败: {e}"))?;
    let status = resp.status();
    let raw = read_text_strict_limited(resp, TAVILY_JSON_MAX_BYTES)
        .await
        .map_err(|e| format!("读取 Tavily 响应失败: {e}"))?;
    if !status.is_success() {
        return Err(format!(
            "Tavily 返回 HTTP {}: {}",
            status.as_u16(),
            truncate_chars(&raw, 200)
        ));
    }
    let parsed: TavilyResponse =
        serde_json::from_str(&raw).map_err(|e| format!("Tavily 响应 JSON 解析失败: {e}"))?;
    let latency_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let mut lines: Vec<String> = Vec::new();
    let mut urls: Vec<String> = Vec::new();
    let mut count = 0usize;

    if let Some(ans) = parsed.answer.filter(|s| !s.trim().is_empty()) {
        lines.push(format!("[AI 综合摘要] {}", truncate_chars(ans.trim(), 520)));
        count += 1;
    }
    for (idx, item) in parsed.results.into_iter().take(5).enumerate() {
        let title = item.title.trim();
        let content = item.content.trim().replace('\n', " ");
        let url = item.url.trim();
        if title.is_empty() && content.is_empty() {
            continue;
        }
        if url.starts_with("http://") || url.starts_with("https://") {
            urls.push(url.to_string());
        }
        let date_tag = item
            .published_date
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(|d| format!(" [{d}]"))
            .unwrap_or_default();
        let domain = extract_short_domain(url);
        let dom_tag = if domain.is_empty() {
            String::new()
        } else {
            format!(" ({domain})")
        };
        if url.starts_with("http://") || url.starts_with("https://") {
            lines.push(format!(
                "[{}] {}{}{}\n    URL: {}\n    摘要: {}",
                idx + 1,
                truncate_chars(title, 90),
                date_tag,
                dom_tag,
                url,
                truncate_chars(&content, 280)
            ));
        } else {
            lines.push(format!(
                "[{}] {}{}{}: {}",
                idx + 1,
                truncate_chars(title, 90),
                date_tag,
                dom_tag,
                truncate_chars(&content, 280)
            ));
        }
        count += 1;
    }

    let formatted = if lines.is_empty() {
        "（Tavily 搜索未返回结果）".to_string()
    } else {
        let mut body = truncate_chars(&lines.join("\n"), 2600);
        body.push_str("\n[核验提示] 请核对发布日期与对象归属；若关键数值被截断，可用 read_webpage 精读上方 URL。");
        body
    };

    Ok(WebSearchOutput {
        provider: "tavily",
        formatted_text: formatted,
        result_count: count,
        latency_ms,
        urls,
    })
}

pub(super) async fn call_tavily_extract(
    http: &SafeHttpClient,
    cfg: &TavilyConfig,
    url: &str,
) -> Result<String, String> {
    let body = json!({ "api_key": cfg.api_key, "urls": [url] });
    let resp = http
        .post(&cfg.extract_endpoint)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("Tavily Extract 请求失败: {e}"))?;
    let status = resp.status();
    let raw = read_text_strict_limited(resp, TAVILY_JSON_MAX_BYTES)
        .await
        .map_err(|e| format!("读取 Tavily Extract 响应失败: {e}"))?;
    if !status.is_success() {
        return Err(format!(
            "Tavily Extract 返回 HTTP {}: {}",
            status.as_u16(),
            truncate_chars(&raw, 180)
        ));
    }
    let parsed: TavilyExtractResponse =
        serde_json::from_str(&raw).map_err(|e| format!("Tavily Extract 响应解析失败: {e}"))?;
    let content = parsed
        .results
        .into_iter()
        .map(|r| r.raw_content.trim().to_string())
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    Ok(super::html_extract::collapse_blank_lines(&content))
}

fn map_tavily_time_range(time_range: Option<&str>) -> Option<&'static str> {
    match time_range.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("day" | "d" | "24h") => Some("day"),
        Some("week" | "w" | "7d") => Some("week"),
        Some("month" | "m" | "30d") => Some("month"),
        Some("year" | "y") => Some("year"),
        _ => None,
    }
}
