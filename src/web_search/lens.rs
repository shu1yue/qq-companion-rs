use super::providers::SerperConfig;
use super::url_guard::{extract_short_domain, normalize_dedup_url};
use super::WebSearchOutput;
use crate::net::{read_text_strict_limited, SafeHttpClient};
use crate::util::truncate_chars;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use tracing::{info, warn};

const LENS_JSON_MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_LENS_MATCHES: usize = 8;

#[derive(Clone)]
pub(super) struct SerpApiConfig {
    pub(super) api_key: String,
    pub(super) endpoint: String,
}

#[derive(Debug, Deserialize)]
struct SerperLensResponse {
    #[serde(default)]
    organic: Vec<LensMatchItem>,
    #[serde(rename = "visualMatches", default)]
    visual_matches: Vec<LensMatchItem>,
    #[serde(rename = "knowledgeGraph", default)]
    knowledge_graph: Option<SerperLensKnowledgeGraph>,
}

#[derive(Debug, Deserialize)]
struct SerpApiLensResponse {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    visual_matches: Vec<LensMatchItem>,
    #[serde(default)]
    organic_results: Vec<LensMatchItem>,
    #[serde(default)]
    knowledge_graph: Option<Value>,
    #[serde(default)]
    related_content: Vec<SerpApiRelatedItem>,
}

#[derive(Debug, Deserialize)]
struct SerpApiRelatedItem {
    #[serde(default)]
    query: String,
}

#[derive(Debug, Deserialize)]
struct LensMatchItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    link: String,
    #[serde(default)]
    source: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SerperLensKnowledgeGraph {
    #[serde(default)]
    title: Option<String>,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

/// 从 Serper `/search` 端点安全推导同域 `/lens` Google Lens 以图搜图端点（同时兼容本地测试 mock 端点）。
pub(super) fn derive_serper_lens_endpoint(search_endpoint: &str) -> Option<String> {
    let trimmed = search_endpoint.trim().trim_end_matches('/');
    let base = trimmed.strip_suffix("/search")?;
    Some(format!("{base}/lens"))
}

fn sanitize_url_for_log(raw: &str) -> String {
    let without_query = raw.split('?').next().unwrap_or(raw);
    truncate_chars(without_query, 64)
}

fn normalize_lens_hl(hl: &str) -> &'static str {
    match hl.trim().to_ascii_lowercase().as_str() {
        "en" => "en",
        "ja" | "jp" => "ja",
        _ => "zh-cn",
    }
}

fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        text.to_string()
    } else {
        text.replace(secret, "***")
    }
}

pub(super) async fn call_serper_lens(
    http: &SafeHttpClient,
    cfg: &SerperConfig,
    image_url: &str,
    hl: &str,
) -> Result<WebSearchOutput, String> {
    let Some(lens_endpoint) = derive_serper_lens_endpoint(&cfg.endpoint) else {
        return Err("当前 Serper 端点无法推导 /lens 以图搜图接口".to_string());
    };
    let clean_url = image_url.trim();
    if !(clean_url.starts_with("http://") || clean_url.starts_with("https://")) {
        return Err("无效的图片 URL，无法进行以图搜图".to_string());
    }
    let clean_hl = normalize_lens_hl(hl);

    let started = Instant::now();
    let body = json!({ "url": clean_url, "hl": clean_hl });
    let resp = http
        .raw()
        .post(&lens_endpoint)
        .header("X-API-KEY", &cfg.api_key)
        .json(&body)
        .timeout(Duration::from_secs(18))
        .send()
        .await
        .map_err(|e| format!("Serper Lens 请求失败: {e}"))?;

    let status = resp.status();
    let raw = read_text_strict_limited(resp, LENS_JSON_MAX_BYTES)
        .await
        .map_err(|e| format!("读取 Serper Lens 响应失败: {e}"))?;
    if !status.is_success() {
        warn!(
            status = status.as_u16(),
            img_host = %sanitize_url_for_log(clean_url),
            "Serper /lens 以图搜图返回非 200 状态码"
        );
        return Err(format!(
            "Serper Lens 返回 HTTP {}: {}",
            status.as_u16(),
            truncate_chars(&raw, 180)
        ));
    }

    let parsed: SerperLensResponse =
        serde_json::from_str(&raw).map_err(|e| format!("Serper Lens JSON 解析失败: {e}"))?;
    let kg_line = parsed.knowledge_graph.and_then(|kg| {
        let mut kg_parts = Vec::new();
        if let Some(t) = kg.title.filter(|s| !s.trim().is_empty()) {
            kg_parts.push(t);
        }
        if let Some(k) = kg.kind.filter(|s| !s.trim().is_empty()) {
            kg_parts.push(format!("({k})"));
        }
        if let Some(d) = kg.description.filter(|s| !s.trim().is_empty()) {
            kg_parts.push(d);
        }
        (!kg_parts.is_empty())
            .then(|| format!("【Lens 实体识别】{}", truncate_chars(&kg_parts.join(" "), 260)))
    });
    let items = parsed.organic.into_iter().chain(parsed.visual_matches);
    Ok(format_lens_output(
        "serper_lens",
        clean_hl,
        clean_url,
        kg_line,
        items,
        Vec::new(),
        started,
    ))
}

pub(super) async fn call_serpapi_lens(
    http: &SafeHttpClient,
    cfg: &SerpApiConfig,
    image_url: &str,
    hl: &str,
) -> Result<WebSearchOutput, String> {
    let clean_url = image_url.trim();
    if !(clean_url.starts_with("http://") || clean_url.starts_with("https://")) {
        return Err("无效的图片 URL，无法进行以图搜图".to_string());
    }
    let clean_hl = normalize_lens_hl(hl);

    let started = Instant::now();
    let resp = http
        .raw()
        .get(&cfg.endpoint)
        .query(&[
            ("engine", "google_lens"),
            ("url", clean_url),
            ("hl", clean_hl),
            ("api_key", cfg.api_key.as_str()),
        ])
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("SerpApi Lens 请求失败: {}", redact_secret(&e.to_string(), &cfg.api_key)))?;

    let status = resp.status();
    let raw = read_text_strict_limited(resp, LENS_JSON_MAX_BYTES)
        .await
        .map_err(|e| format!("读取 SerpApi Lens 响应失败: {}", redact_secret(&e.to_string(), &cfg.api_key)))?;
    if !status.is_success() {
        warn!(
            status = status.as_u16(),
            img_host = %sanitize_url_for_log(clean_url),
            "SerpApi Google Lens 以图搜图返回非 200 状态码"
        );
        let safe_raw = redact_secret(&raw, &cfg.api_key);
        return Err(format!(
            "SerpApi Lens 返回 HTTP {}: {}",
            status.as_u16(),
            truncate_chars(&safe_raw, 180)
        ));
    }

    let parsed: SerpApiLensResponse = serde_json::from_str(&raw)
        .map_err(|e| format!("SerpApi Lens JSON 解析失败: {e}"))?;
    if let Some(err_msg) = parsed.error.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let safe_err = redact_secret(err_msg, &cfg.api_key);
        warn!(
            img_host = %sanitize_url_for_log(clean_url),
            error = %truncate_chars(&safe_err, 120),
            "SerpApi Google Lens 返回业务错误"
        );
        return Err(format!("SerpApi Lens 返回错误: {}", truncate_chars(&safe_err, 180)));
    }

    let kg_line = parsed
        .knowledge_graph
        .as_ref()
        .and_then(extract_serpapi_kg_line);
    let related_queries: Vec<String> = parsed
        .related_content
        .into_iter()
        .map(|r| r.query.trim().to_string())
        .filter(|q| !q.is_empty())
        .take(4)
        .collect();
    let items = parsed.visual_matches.into_iter().chain(parsed.organic_results);
    Ok(format_lens_output(
        "serpapi_lens",
        clean_hl,
        clean_url,
        kg_line,
        items,
        related_queries,
        started,
    ))
}

fn extract_serpapi_kg_line(val: &Value) -> Option<String> {
    fn format_kg_obj(obj: &serde_json::Map<String, Value>) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(t) = obj.get("title").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            parts.push(t.to_string());
        }
        if let Some(k) = obj
            .get("subtitle")
            .or_else(|| obj.get("type"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(format!("({k})"));
        }
        if let Some(d) = obj.get("description").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            parts.push(d.to_string());
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    }

    let summary = match val {
        Value::Object(obj) => format_kg_obj(obj),
        Value::Array(arr) => {
            let items: Vec<String> = arr
                .iter()
                .filter_map(Value::as_object)
                .filter_map(format_kg_obj)
                .take(2)
                .collect();
            (!items.is_empty()).then(|| items.join("；"))
        }
        _ => None,
    }?;
    Some(format!("【Lens 实体识别】{}", truncate_chars(&summary, 260)))
}

fn format_lens_output<I>(
    provider: &'static str,
    clean_hl: &'static str,
    clean_url: &str,
    kg_line: Option<String>,
    items: I,
    related_queries: Vec<String>,
    started: Instant,
) -> WebSearchOutput
where
    I: IntoIterator<Item = LensMatchItem>,
{
    let mut lines = Vec::new();
    let mut urls = Vec::new();
    let mut seen = HashSet::new();

    if let Some(kg) = kg_line {
        lines.push(kg);
    }

    let mut rank = 0usize;
    for item in items {
        let title = item.title.trim();
        let link = item.link.trim();
        if title.is_empty() {
            continue;
        }
        let dedup_key = if !link.is_empty() {
            normalize_dedup_url(link)
        } else {
            title.to_lowercase()
        };
        if !seen.insert(dedup_key) {
            continue;
        }
        rank += 1;
        let src = item
            .source
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .or_else(|| (!link.is_empty()).then(|| extract_short_domain(link)))
            .unwrap_or_default();
        let src_tag = if src.is_empty() {
            String::new()
        } else {
            format!(" [{src}]")
        };
        let url_tail = if link.is_empty() {
            String::new()
        } else {
            urls.push(link.to_string());
            format!(" | {}", truncate_chars(link, 120))
        };
        lines.push(format!(
            "{rank}. {}{src_tag}{url_tail}",
            truncate_chars(title, 110)
        ));
        if rank >= MAX_LENS_MATCHES {
            break;
        }
    }

    if rank == 0 && !related_queries.is_empty() {
        lines.push(format!(
            "【Lens 关联线索】{}",
            truncate_chars(&related_queries.join(" / "), 200)
        ));
    }

    let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
    info!(
        provider = provider,
        hl = clean_hl,
        matches = rank,
        img_host = %sanitize_url_for_log(clean_url),
        elapsed_ms = format!("{latency_ms:.0}"),
        "Google Lens 以图搜图完成"
    );

    if lines.is_empty() {
        return WebSearchOutput {
            provider,
            formatted_text: "（Google Lens 以图搜图未命中高置信度原图出处；如仍拿不准人物或角色名，请仅评画面本身或坦承脸盲，严禁瞎猜）".to_string(),
            result_count: 0,
            latency_ms,
            urls: Vec::new(),
        };
    }

    let formatted_text = format!(
        "【Google Lens 以图搜图命中（共 {} 条视觉相似出处，按视觉相似度排序；请结合画面本身交叉核对最贴合的人物/角色/作品名，必要时可继续用 web_search 补查背景）】\n{}",
        rank,
        lines.join("\n")
    );
    WebSearchOutput {
        provider,
        formatted_text,
        result_count: rank.max(usize::from(!lines.is_empty())),
        latency_ms,
        urls,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_serper_lens_endpoint_maps_search_to_lens() {
        assert_eq!(
            derive_serper_lens_endpoint("https://google.serper.dev/search").as_deref(),
            Some("https://google.serper.dev/lens")
        );
        assert_eq!(
            derive_serper_lens_endpoint("http://127.0.0.1:9999/search/").as_deref(),
            Some("http://127.0.0.1:9999/lens")
        );
        assert!(derive_serper_lens_endpoint("https://example.com/other").is_none());
    }

    #[test]
    fn sanitize_url_for_log_strips_rkey_query_string() {
        assert_eq!(
            sanitize_url_for_log("https://multimedia.nt.qq.com.cn/download?appid=1407&rkey=SECRET"),
            "https://multimedia.nt.qq.com.cn/download"
        );
    }

    #[test]
    fn extract_serpapi_kg_handles_object_and_array() {
        let obj = json!({"title": "Mona Lisa", "subtitle": "Painting", "description": "Leonardo da Vinci"});
        assert!(extract_serpapi_kg_line(&obj).unwrap().contains("Mona Lisa (Painting)"));
        let arr = json!([{"title": "银狼", "subtitle": "崩坏：星穹铁道"}]);
        assert!(extract_serpapi_kg_line(&arr).unwrap().contains("银狼 (崩坏：星穹铁道)"));
    }

    #[test]
    fn redact_secret_masks_api_key_in_error_text() {
        assert_eq!(
            redact_secret("GET https://serpapi.com/search.json?api_key=abc123 failed", "abc123"),
            "GET https://serpapi.com/search.json?api_key=*** failed"
        );
    }
}
