use super::providers::SerperConfig;
use super::url_guard::{extract_short_domain, normalize_dedup_url};
use super::WebSearchOutput;
use crate::net::{read_text_strict_limited, SafeHttpClient};
use crate::util::truncate_chars;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;
use std::time::{Duration, Instant};
use tracing::{info, warn};

const LENS_JSON_MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_LENS_MATCHES: usize = 8;

#[derive(Debug, Deserialize)]
struct SerperLensResponse {
    #[serde(default)]
    organic: Vec<SerperLensItem>,
    #[serde(rename = "visualMatches", default)]
    visual_matches: Vec<SerperLensItem>,
    #[serde(rename = "knowledgeGraph", default)]
    knowledge_graph: Option<SerperLensKnowledgeGraph>,
}

#[derive(Debug, Deserialize)]
struct SerperLensItem {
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
    let clean_hl = match hl.trim().to_ascii_lowercase().as_str() {
        "en" => "en",
        "ja" | "jp" => "ja",
        _ => "zh-cn",
    };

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
    let mut lines = Vec::new();
    let mut urls = Vec::new();
    let mut seen = HashSet::new();

    if let Some(kg) = parsed.knowledge_graph {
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
        if !kg_parts.is_empty() {
            lines.push(format!(
                "【Lens 实体识别】{}",
                truncate_chars(&kg_parts.join(" "), 260)
            ));
        }
    }

    let items = if !parsed.organic.is_empty() {
        parsed.organic
    } else {
        parsed.visual_matches
    };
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

    let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
    info!(
        provider = "serper_lens",
        hl = clean_hl,
        matches = rank,
        img_host = %sanitize_url_for_log(clean_url),
        elapsed_ms = format!("{latency_ms:.0}"),
        "Google Lens 以图搜图完成"
    );

    if lines.is_empty() {
        return Ok(WebSearchOutput {
            provider: "serper_lens",
            formatted_text: "（Google Lens 以图搜图未命中高置信度原图出处；如仍拿不准人物或角色名，请仅评画面本身或坦承脸盲，严禁瞎猜）".to_string(),
            result_count: 0,
            latency_ms,
            urls: Vec::new(),
        });
    }

    let formatted_text = format!(
        "【Google Lens 以图搜图命中（共 {} 条视觉相似出处，按视觉相似度排序；请结合画面本身交叉核对最贴合的人物/角色/作品名，必要时可继续用 web_search 补查背景）】\n{}",
        rank,
        lines.join("\n")
    );
    Ok(WebSearchOutput {
        provider: "serper_lens",
        formatted_text,
        result_count: rank,
        latency_ms,
        urls,
    })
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
}
