use super::url_guard::normalize_url_for_allowlist;
use super::{EngineBatch, SearchHit};
use crate::net::{read_text_strict_limited, SafeHttpClient};
use crate::util::truncate_chars;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Duration;
use tracing::{info, warn};

const SEARCH_JSON_MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct SerperConfig {
    pub(super) api_key: String,
    pub(super) endpoint: String,
}

#[derive(Clone)]
pub(super) struct AnySearchConfig {
    pub(super) endpoint: String,
    pub(super) api_key: String,
}

#[derive(Debug, Deserialize)]
struct SerperResponse {
    #[serde(default)]
    organic: Vec<SerperOrganicItem>,
    #[serde(rename = "answerBox", default)]
    answer_box: Option<SerperAnswerBox>,
    #[serde(rename = "knowledgeGraph", default)]
    knowledge_graph: Option<SerperKnowledgeGraph>,
}

#[derive(Debug, Deserialize)]
struct SerperOrganicItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    link: String,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    date: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SerperAnswerBox {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    snippet: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SerperKnowledgeGraph {
    #[serde(default)]
    title: Option<String>,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SerperNewsResponse {
    #[serde(default)]
    news: Vec<SerperNewsItem>,
}

#[derive(Debug, Deserialize)]
struct SerperNewsItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    link: String,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    source: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AnySearchEnvelope {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    data: Option<AnySearchData>,
}

#[derive(Debug, Deserialize)]
struct AnySearchData {
    #[serde(default)]
    results: Vec<AnySearchItem>,
}

#[derive(Debug, Deserialize)]
struct AnySearchItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    content: String,
}

pub(super) async fn call_serper(
    http: &SafeHttpClient,
    cfg: &SerperConfig,
    query: &str,
    time_range: Option<&str>,
) -> Result<EngineBatch, String> {
    let hl = if has_cjk(query) { "zh-cn" } else { "en" };
    let tr = time_range.map(|s| s.trim().to_ascii_lowercase());
    let is_day_range = matches!(tr.as_deref(), Some("day" | "d" | "24h"));
    let is_week_range = matches!(tr.as_deref(), Some("week" | "w" | "7d"));
    let is_year_range = matches!(tr.as_deref(), Some("year" | "y"));
    // 彻底取消硬编码快讯词表：除精确引号词与显式 year 榜单外，一律 0 额外延迟并发查 /news，杜绝漏抓突发官宣
    let want_news = !query.contains('"') && !is_year_range;
    let news_ep_opt = if want_news {
        derive_serper_news_endpoint(&cfg.endpoint)
    } else {
        None
    };
    let news_tbs = if is_day_range {
        Some("qdr:d")
    } else if matches!(tr.as_deref(), Some("month" | "m" | "30d")) {
        Some("qdr:m")
    } else {
        Some("qdr:w")
    };
    // 仅当真正并发请求 /news（带 qdr:d）时才放宽 /search 的 day 过滤；否则（如引号精确搜）务必保留 qdr:d
    let web_tbs = if is_day_range && news_ep_opt.is_some() {
        None
    } else {
        map_serper_tbs(time_range)
    };
    let max_news_take = if is_day_range || is_week_range { 4 } else { 3 };

    if let Some(news_ep) = news_ep_opt {
        let (web_res, news_hits) = tokio::join!(
            call_serper_web(http, cfg, query, web_tbs, hl),
            call_serper_news_with_fallback(http, &news_ep, &cfg.api_key, query, hl, news_tbs)
        );
        let mut batch = match web_res {
            Ok(b) => b,
            Err(web_err) => {
                if news_hits.is_empty() {
                    return Err(web_err);
                }
                EngineBatch {
                    provider: "serper",
                    highlights: Vec::new(),
                    hits: Vec::new(),
                }
            }
        };
        if !news_hits.is_empty() {
            let news_count = news_hits.len();
            let news_first = is_day_range || is_week_range;
            let mut merged: Vec<SearchHit> = Vec::with_capacity(10);
            let mut seen: HashSet<String> = HashSet::new();
            let mut push_unique = |hit: SearchHit| {
                if merged.len() >= 10 {
                    return;
                }
                let key = normalize_url_for_allowlist(&hit.url);
                if key.is_empty() || seen.insert(key) {
                    merged.push(hit);
                }
            };
            if news_first {
                for hit in news_hits.into_iter().take(max_news_take) {
                    push_unique(hit);
                }
                for hit in batch.hits {
                    push_unique(hit);
                }
            } else {
                for hit in batch.hits.into_iter().take(7) {
                    push_unique(hit);
                }
                for hit in news_hits.into_iter().take(max_news_take) {
                    push_unique(hit);
                }
            }
            batch.hits = merged;
            info!(
                query = query,
                news_hits = news_count,
                news_first = news_first,
                news_tbs = news_tbs.unwrap_or("none"),
                merged_total = batch.hits.len(),
                "Serper Google News 实时快讯并发命中并合并"
            );
        }
        return Ok(batch);
    }

    call_serper_web(http, cfg, query, web_tbs, hl).await
}

async fn call_serper_web(
    http: &SafeHttpClient,
    cfg: &SerperConfig,
    query: &str,
    tbs: Option<&'static str>,
    hl: &'static str,
) -> Result<EngineBatch, String> {
    let mut body = json!({ "q": query, "hl": hl, "num": 7 });
    if let Some(t) = tbs {
        body["tbs"] = Value::String(t.to_string());
    }
    let resp = http
        .raw()
        .post(&cfg.endpoint)
        .header("X-API-KEY", &cfg.api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("Serper 请求失败: {e}"))?;

    let status = resp.status();
    let raw = read_text_strict_limited(resp, SEARCH_JSON_MAX_BYTES)
        .await
        .map_err(|e| format!("读取 Serper 响应失败: {e}"))?;
    if !status.is_success() {
        return Err(format!(
            "Serper 返回 HTTP {}: {}",
            status.as_u16(),
            truncate_chars(&raw, 200)
        ));
    }
    let parsed: SerperResponse =
        serde_json::from_str(&raw).map_err(|e| format!("Serper 响应 JSON 解析失败: {e}"))?;

    let mut highlights = Vec::new();
    if let Some(ab) = parsed.answer_box {
        let parts: Vec<String> = [ab.title, ab.answer, ab.snippet]
            .into_iter()
            .flatten()
            .filter(|s| !s.trim().is_empty())
            .collect();
        if !parts.is_empty() {
            highlights.push(format!(
                "[Google 精选直答] {}",
                truncate_chars(&parts.join(" | "), 320)
            ));
        }
    }
    if let Some(kg) = parsed.knowledge_graph {
        let mut parts = Vec::new();
        if let Some(t) = kg.title.filter(|s| !s.trim().is_empty()) {
            parts.push(t);
        }
        if let Some(k) = kg.kind.filter(|s| !s.trim().is_empty()) {
            parts.push(format!("({k})"));
        }
        if let Some(d) = kg.description.filter(|s| !s.trim().is_empty()) {
            parts.push(d);
        }
        if !parts.is_empty() {
            highlights.push(format!("[知识图谱] {}", truncate_chars(&parts.join(" "), 300)));
        }
    }

    let hits = parsed
        .organic
        .into_iter()
        .take(7)
        .filter(|i| !i.title.trim().is_empty() || !i.snippet.trim().is_empty())
        .map(|i| SearchHit {
            source_tag: "Google",
            title: i.title.trim().to_string(),
            url: i.link.trim().to_string(),
            snippet: i.snippet.trim().replace('\n', " "),
            date: i.date.map(|d| d.trim().to_string()).filter(|d| !d.is_empty()),
        })
        .collect();

    Ok(EngineBatch {
        provider: "serper",
        highlights,
        hits,
    })
}

/// 并发查 Serper `/news`：仅当带 `tbs` 正常返回 200 且空结果时，才补打一次无 `tbs` 兜底；
/// 若遇到 HTTP 4xx/5xx（如 400 Not enough credits）或网络异常则直接短路，绝不白重试第 2 遍。
async fn call_serper_news_with_fallback(
    http: &SafeHttpClient,
    news_endpoint: &str,
    api_key: &str,
    query: &str,
    hl: &'static str,
    news_tbs: Option<&'static str>,
) -> Vec<SearchHit> {
    match call_serper_news(http, news_endpoint, api_key, query, hl, news_tbs).await {
        Ok(hits) if !hits.is_empty() || news_tbs.is_none() => hits,
        Ok(_) => call_serper_news(http, news_endpoint, api_key, query, hl, None)
            .await
            .unwrap_or_default(),
        Err(()) => Vec::new(),
    }
}

async fn call_serper_news(
    http: &SafeHttpClient,
    news_endpoint: &str,
    api_key: &str,
    query: &str,
    hl: &'static str,
    news_tbs: Option<&'static str>,
) -> Result<Vec<SearchHit>, ()> {
    let mut body = json!({ "q": query, "hl": hl, "num": 5 });
    if let Some(t) = news_tbs {
        body["tbs"] = Value::String(t.to_string());
    }
    let resp = match http
        .raw()
        .post(news_endpoint)
        .header("X-API-KEY", api_key)
        .json(&body)
        .timeout(Duration::from_secs(6))
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            warn!(query = query, error = %err, "Serper /news 实时快讯请求异常");
            return Err(());
        }
    };
    if !resp.status().is_success() {
        warn!(
            query = query,
            status = resp.status().as_u16(),
            "Serper /news 实时快讯返回非 200 状态码"
        );
        return Err(());
    }
    let raw = match read_text_strict_limited(resp, SEARCH_JSON_MAX_BYTES).await {
        Ok(s) => s,
        Err(err) => {
            warn!(query = query, error = %err, "读取 Serper /news 响应失败");
            return Err(());
        }
    };
    let parsed: SerperNewsResponse = match serde_json::from_str(&raw) {
        Ok(p) => p,
        Err(err) => {
            warn!(query = query, error = %err, "解析 Serper /news JSON 失败");
            return Err(());
        }
    };
    Ok(parsed
        .news
        .into_iter()
        .take(5)
        .filter(|i| !i.title.trim().is_empty())
        .map(|i| {
            let mut snip = i.snippet.trim().replace('\n', " ");
            if let Some(src) = i.source.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                snip = if snip.is_empty() {
                    format!("[{src}]")
                } else {
                    format!("[{src}] {snip}")
                };
            }
            SearchHit {
                source_tag: "Google News",
                title: i.title.trim().to_string(),
                url: i.link.trim().to_string(),
                snippet: snip,
                date: i.date.map(|d| d.trim().to_string()).filter(|d| !d.is_empty()),
            }
        })
        .collect())
}

pub(super) async fn call_anysearch(
    http: &SafeHttpClient,
    cfg: &AnySearchConfig,
    query: &str,
) -> Result<EngineBatch, String> {
    let body = json!({ "query": query, "max_results": 6 });
    let mut req = http.raw().post(&cfg.endpoint).json(&body);
    if !cfg.api_key.is_empty() {
        req = req.bearer_auth(&cfg.api_key);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("AnySearch 请求失败: {e}"))?;
    let status = resp.status();
    let raw = read_text_strict_limited(resp, SEARCH_JSON_MAX_BYTES)
        .await
        .map_err(|e| format!("读取 AnySearch 响应失败: {e}"))?;
    if !status.is_success() {
        return Err(format!(
            "AnySearch 返回 HTTP {}: {}",
            status.as_u16(),
            truncate_chars(&raw, 200)
        ));
    }
    let parsed: AnySearchEnvelope =
        serde_json::from_str(&raw).map_err(|e| format!("AnySearch 响应 JSON 解析失败: {e}"))?;
    if parsed.code != 0 {
        return Err(format!("AnySearch 返回业务错误码 {}", parsed.code));
    }
    let items = parsed.data.map(|d| d.results).unwrap_or_default();
    let hits = items
        .into_iter()
        .take(6)
        .filter_map(|i| {
            let title = i.title.trim().to_string();
            let snip = i.snippet.trim().replace('\n', " ");
            let cont = i.content.trim().replace('\n', " ");
            let body_txt = if cont.chars().count() > snip.chars().count() {
                cont
            } else {
                snip
            };
            if title.is_empty() && body_txt.is_empty() {
                return None;
            }
            Some(SearchHit {
                source_tag: "AnySearch",
                title,
                url: i.url.trim().to_string(),
                snippet: body_txt,
                date: None,
            })
        })
        .collect();
    Ok(EngineBatch {
        provider: "anysearch",
        highlights: Vec::new(),
        hits,
    })
}

fn map_serper_tbs(time_range: Option<&str>) -> Option<&'static str> {
    match time_range.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("day" | "d" | "24h") => Some("qdr:d"),
        Some("week" | "w" | "7d") => Some("qdr:w"),
        Some("month" | "m" | "30d") => Some("qdr:m"),
        Some("year" | "y") => Some("qdr:y"),
        _ => None,
    }
}

fn derive_serper_news_endpoint(search_endpoint: &str) -> Option<String> {
    let trimmed = search_endpoint.trim().trim_end_matches('/');
    trimmed.strip_suffix("/search").map(|base| format!("{base}/news"))
}

fn has_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        ('\u{4E00}'..='\u{9FFF}').contains(&c)
            || ('\u{3400}'..='\u{4DBF}').contains(&c)
            || ('\u{3040}'..='\u{30FF}').contains(&c)
    })
}
