mod fetch;
mod html_extract;
mod html_table;
mod lens;
mod providers;
mod tavily;
mod url_guard;

pub use url_guard::{extract_http_urls_from_text, normalize_url_for_allowlist};

use crate::config::BridgeConfig;
use crate::net::{NetError, SafeHttpClient};
use crate::util::{lock_unpoisoned, truncate_chars};
use lens::SerpApiConfig;
use providers::{call_anysearch, call_serper, AnySearchConfig, SerperConfig};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tavily::{call_tavily, TavilyConfig};
use tracing::{info, warn};
use url_guard::{extract_short_domain, normalize_dedup_url};

const QUOTA_BLOCKED_COOLDOWN: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone)]
pub struct WebSearchOutput {
    pub provider: &'static str,
    pub formatted_text: String,
    pub result_count: usize,
    pub latency_ms: f64,
    pub urls: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct WebFetchOutput {
    pub provider: &'static str,
    pub formatted_text: String,
    pub chars: usize,
    pub latency_ms: f64,
}

#[derive(Debug, Clone)]
pub(super) struct SearchHit {
    pub(super) source_tag: &'static str,
    pub(super) title: String,
    pub(super) url: String,
    pub(super) snippet: String,
    pub(super) date: Option<String>,
}

pub(super) struct EngineBatch {
    pub(super) provider: &'static str,
    pub(super) highlights: Vec<String>,
    pub(super) hits: Vec<SearchHit>,
}

/// 外部三引擎实时联网搜证 + 安全网页精读客户端（统一收口到 `crate::net::SafeHttpClient`）。
#[derive(Clone)]
pub struct WebSearchClient {
    api_http: SafeHttpClient,
    fetch_http: SafeHttpClient,
    serper: Option<SerperConfig>,
    serpapi: Option<SerpApiConfig>,
    serper_blocked_until: Arc<Mutex<Option<Instant>>>,
    serpapi_blocked_until: Arc<Mutex<Option<Instant>>>,
    anysearch: Option<AnySearchConfig>,
    anysearch_timeout_ms: u64,
    tavily: Option<TavilyConfig>,
    web_fetch_max_chars: usize,
}

impl WebSearchClient {
    pub fn from_config(cfg: &BridgeConfig) -> Result<Option<Self>, NetError> {
        let serper = if !cfg.serper_api_key.trim().is_empty()
            && !cfg.serper_endpoint.trim().is_empty()
        {
            Some(SerperConfig {
                api_key: cfg.serper_api_key.trim().to_string(),
                endpoint: cfg.serper_endpoint.trim().to_string(),
            })
        } else {
            None
        };

        let serpapi = if !cfg.serpapi_api_key.trim().is_empty()
            && !cfg.serpapi_endpoint.trim().is_empty()
        {
            Some(SerpApiConfig {
                api_key: cfg.serpapi_api_key.trim().to_string(),
                endpoint: cfg.serpapi_endpoint.trim().to_string(),
            })
        } else {
            None
        };

        let anysearch = if cfg.anysearch_enabled && !cfg.anysearch_endpoint.trim().is_empty() {
            Some(AnySearchConfig {
                endpoint: cfg.anysearch_endpoint.trim().to_string(),
                api_key: cfg.anysearch_api_key.trim().to_string(),
            })
        } else {
            None
        };

        let tavily = if !cfg.tavily_api_key.trim().is_empty()
            && !cfg.tavily_endpoint.trim().is_empty()
        {
            Some(TavilyConfig {
                api_key: cfg.tavily_api_key.trim().to_string(),
                endpoint: cfg.tavily_endpoint.trim().to_string(),
                extract_endpoint: cfg.tavily_extract_endpoint.trim().to_string(),
            })
        } else {
            None
        };

        if serper.is_none() && serpapi.is_none() && anysearch.is_none() && tavily.is_none() {
            return Ok(None);
        }

        let api_http = SafeHttpClient::new_endpoint(
            Duration::from_secs(12),
            Duration::from_secs(4),
            None,
        )?;
        let fetch_http = SafeHttpClient::new_with_local_policy(
            Duration::from_secs(7),
            Duration::from_secs(3),
            cfg.allow_local_fetch_for_tests,
            None,
        )?;

        Ok(Some(Self {
            api_http,
            fetch_http,
            serper,
            serpapi,
            serper_blocked_until: Arc::new(Mutex::new(None)),
            serpapi_blocked_until: Arc::new(Mutex::new(None)),
            anysearch,
            anysearch_timeout_ms: cfg.anysearch_timeout_ms.max(500),
            tavily,
            web_fetch_max_chars: cfg.web_fetch_max_chars.clamp(500, 6000),
        }))
    }

    /// 仅限集成测试调用：允许 `fetch_webpage` 访问本地 `127.0.0.1` mock 网页服务。
    pub fn with_allow_loopback_fetch(mut self, allow: bool) -> Self {
        if let Ok(client) = SafeHttpClient::new_with_local_policy(
            Duration::from_secs(7),
            Duration::from_secs(3),
            allow,
            None,
        ) {
            self.fetch_http = client;
        }
        self
    }

    fn is_serper_cooling(&self) -> bool {
        lock_unpoisoned(&self.serper_blocked_until).is_some_and(|until| Instant::now() < until)
    }

    fn is_serpapi_cooling(&self) -> bool {
        lock_unpoisoned(&self.serpapi_blocked_until).is_some_and(|until| Instant::now() < until)
    }

    fn trip_serper_cooldown_if_quota_err(&self, err: &str) {
        if is_quota_or_auth_error(err) {
            *lock_unpoisoned(&self.serper_blocked_until) =
                Some(Instant::now() + QUOTA_BLOCKED_COOLDOWN);
            warn!(
                cooldown_secs = QUOTA_BLOCKED_COOLDOWN.as_secs(),
                error = %err,
                "Serper 额度耗尽或鉴权失败，启动长冷却熔断并自动绕行备用引擎"
            );
        }
    }

    fn trip_serpapi_cooldown_if_quota_err(&self, err: &str) {
        if is_quota_or_auth_error(err) {
            *lock_unpoisoned(&self.serpapi_blocked_until) =
                Some(Instant::now() + QUOTA_BLOCKED_COOLDOWN);
            warn!(
                cooldown_secs = QUOTA_BLOCKED_COOLDOWN.as_secs(),
                error = %err,
                "SerpApi 额度耗尽或鉴权失败，启动长冷却熔断"
            );
        }
    }

    pub fn supports_reverse_image_search(&self) -> bool {
        self.serpapi.is_some()
            || self
                .serper
                .as_ref()
                .and_then(|s| lens::derive_serper_lens_endpoint(&s.endpoint))
                .is_some()
    }

    pub async fn reverse_image_search(
        &self,
        image_url: &str,
        hl: Option<&str>,
    ) -> Result<WebSearchOutput, String> {
        let lang = hl.unwrap_or("zh-cn");
        let serper_lens_ready = self
            .serper
            .as_ref()
            .filter(|s| lens::derive_serper_lens_endpoint(&s.endpoint).is_some());
        let mut last_err: Option<String> = None;

        if let Some(serpapi) = self.serpapi.as_ref() {
            if !self.is_serpapi_cooling() || serper_lens_ready.is_none() {
                match lens::call_serpapi_lens(&self.api_http, serpapi, image_url, lang).await {
                    Ok(out) => return Ok(out),
                    Err(err) => {
                        self.trip_serpapi_cooldown_if_quota_err(&err);
                        if serper_lens_ready.is_some() {
                            warn!(error = %err, "SerpApi Lens 失败，自动回落至 Serper Lens");
                        }
                        last_err = Some(err);
                    }
                }
            }
        }

        if let Some(serper) = serper_lens_ready {
            if !self.is_serper_cooling() || last_err.is_none() {
                match lens::call_serper_lens(&self.api_http, serper, image_url, lang).await {
                    Ok(out) => return Ok(out),
                    Err(err) => {
                        self.trip_serper_cooldown_if_quota_err(&err);
                        return Err(err);
                    }
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            "未配置 SerpApi 或 Serper 密钥，无法调用 Google Lens 以图搜图".to_string()
        }))
    }

    pub async fn search(
        &self,
        query: &str,
        time_range: Option<&str>,
        prefer_tavily: bool,
    ) -> Result<WebSearchOutput, String> {
        let q = truncate_chars(query.trim(), 240);
        if q.is_empty() {
            return Err("搜索关键词为空".to_string());
        }

        if prefer_tavily {
            if let Some(tav) = self.tavily.as_ref() {
                match call_tavily(&self.api_http, tav, &q, time_range).await {
                    Ok(out) if out.result_count > 0 => {
                        log_search_ok(&out, &q);
                        return Ok(out);
                    }
                    Ok(_) => warn!(query = %q, "Tavily 返回空结果，自动回落至 Serper/AnySearch"),
                    Err(err) => warn!(query = %q, error = %err, "Tavily 搜索异常，自动回落至 Serper/AnySearch"),
                }
            }
        }

        let t0 = Instant::now();
        if let Some(primary) = self.run_primary_engines(&q, time_range, t0).await {
            return Ok(primary);
        }

        if let Some(tav) = self.tavily.as_ref() {
            if !prefer_tavily {
                let out = call_tavily(&self.api_http, tav, &q, time_range).await?;
                log_search_ok(&out, &q);
                return Ok(out);
            }
        }

        Err("所有可用搜索引擎均未返回有效结果".to_string())
    }

    async fn run_primary_engines(
        &self,
        q: &str,
        time_range: Option<&str>,
        t0: Instant,
    ) -> Option<WebSearchOutput> {
        let has_fallback = self.anysearch.is_some() || self.tavily.is_some();
        let active_serper = self
            .serper
            .as_ref()
            .filter(|_| !(has_fallback && self.is_serper_cooling()));
        match (active_serper, self.anysearch.as_ref()) {
            (Some(serp), Some(any)) => {
                let any_ms = self.anysearch_timeout_ms;
                let (serp_res, any_res) = tokio::join!(
                    call_serper(&self.api_http, serp, q, time_range),
                    async {
                        match tokio::time::timeout(
                            Duration::from_millis(any_ms),
                            call_anysearch(&self.api_http, any, q),
                        )
                        .await
                        {
                            Ok(r) => r,
                            Err(_) => Err(format!("AnySearch 并行 {any_ms}ms 软超时")),
                        }
                    }
                );
                let mut batches = Vec::new();
                let mut serper_ok_empty = false;
                match serp_res {
                    Ok(b) if !b.hits.is_empty() || !b.highlights.is_empty() => batches.push(b),
                    Ok(_) => serper_ok_empty = true,
                    Err(err) => {
                        self.trip_serper_cooldown_if_quota_err(&err);
                        warn!(query = q, error = %err, "Serper 谷歌搜索异常");
                    }
                }
                match any_res {
                    Ok(b) if !b.hits.is_empty() || !b.highlights.is_empty() => batches.push(b),
                    Ok(_) => {}
                    Err(err) => warn!(query = q, error = %err, "AnySearch 并发交叉检索未就绪"),
                }
                if !batches.is_empty() {
                    let out = merge_batches(batches, t0.elapsed().as_secs_f64() * 1000.0);
                    log_search_ok(&out, q);
                    return Some(out);
                }
                // 仅当主引擎 Serper 健康返回空结果时才触发精确引号缩词提示；Serper 报错时继续降级 Tavily
                if serper_ok_empty && q.contains('"') {
                    return Some(strict_quote_empty_hint("serper", t0.elapsed().as_secs_f64() * 1000.0));
                }
            }
            (Some(serp), None) => match call_serper(&self.api_http, serp, q, time_range).await {
                Ok(b) if !b.hits.is_empty() || !b.highlights.is_empty() => {
                    let out = merge_batches(vec![b], t0.elapsed().as_secs_f64() * 1000.0);
                    log_search_ok(&out, q);
                    return Some(out);
                }
                Ok(_) => {
                    if q.contains('"') {
                        return Some(strict_quote_empty_hint(
                            "serper",
                            t0.elapsed().as_secs_f64() * 1000.0,
                        ));
                    }
                    warn!(query = q, "Serper 返回空结果，尝试降级至 Tavily");
                }
                Err(err) => {
                    self.trip_serper_cooldown_if_quota_err(&err);
                    warn!(query = q, error = %err, "Serper 谷歌搜索异常，自动降级至 Tavily");
                }
            },
            (None, Some(any)) => match call_anysearch(&self.api_http, any, q).await {
                Ok(b) if !b.hits.is_empty() || !b.highlights.is_empty() => {
                    let out = merge_batches(vec![b], t0.elapsed().as_secs_f64() * 1000.0);
                    log_search_ok(&out, q);
                    return Some(out);
                }
                Ok(_) => {
                    if q.contains('"') {
                        return Some(strict_quote_empty_hint(
                            "anysearch",
                            t0.elapsed().as_secs_f64() * 1000.0,
                        ));
                    }
                    warn!(query = q, "AnySearch 返回空结果，尝试降级至 Tavily");
                }
                Err(err) => warn!(query = q, error = %err, "AnySearch 搜索异常，自动降级至 Tavily"),
            },
            (None, None) => {}
        }
        None
    }

    pub async fn fetch_webpage(
        &self,
        raw_url: &str,
        focus: Option<&str>,
    ) -> Result<WebFetchOutput, String> {
        fetch::fetch_webpage_impl(
            &self.fetch_http,
            &self.api_http,
            self.tavily.as_ref(),
            raw_url,
            focus,
            self.web_fetch_max_chars,
        )
        .await
    }
}

fn is_quota_or_auth_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("not enough credits")
        || lower.contains("run out of searches")
        || lower.contains("http 401")
        || lower.contains("http 402")
        || lower.contains("http 403")
        || lower.contains("http 429")
        || lower.contains("unauthorized")
        || lower.contains("invalid api key")
        || lower.contains("quota")
}

fn log_search_ok(out: &WebSearchOutput, query: &str) {
    info!(
        provider = out.provider,
        query = query,
        results = out.result_count,
        elapsed_ms = format!("{:.0}", out.latency_ms),
        "外部联网搜索完成"
    );
}

fn strict_quote_empty_hint(provider: &'static str, latency_ms: f64) -> WebSearchOutput {
    WebSearchOutput {
        provider,
        formatted_text: "（精确双引号词条未查到完全匹配结果！请把双引号缩短到 2～3 字最核心词根，去掉修饰后缀，并搭配一个贴合当前群聊语境的领域词重新搜索！）".to_string(),
        result_count: 0,
        latency_ms,
        urls: Vec::new(),
    }
}

fn merge_batches(batches: Vec<EngineBatch>, wall_ms: f64) -> WebSearchOutput {
    let has_serper = batches.iter().any(|b| b.provider == "serper");
    let has_any = batches.iter().any(|b| b.provider == "anysearch");
    let provider = match (has_serper, has_any) {
        (true, true) => "serper+anysearch",
        (true, false) => "serper",
        (false, true) => "anysearch",
        (false, false) => "web",
    };

    let mut lines: Vec<String> = Vec::new();
    let mut urls: Vec<String> = Vec::new();
    let mut seen_urls: HashSet<String> = HashSet::new();
    let mut count = 0usize;

    for b in &batches {
        for hl in &b.highlights {
            lines.push(hl.clone());
            count += 1;
        }
    }

    let mut hit_idx = 0usize;
    let max_len = batches.iter().map(|b| b.hits.len()).max().unwrap_or(0);
    for rank in 0..max_len {
        if hit_idx >= 10 {
            break;
        }
        for b in &batches {
            if hit_idx >= 10 {
                break;
            }
            let Some(hit) = b.hits.get(rank) else {
                continue;
            };
            let norm_url = normalize_dedup_url(&hit.url);
            if !norm_url.is_empty() && !seen_urls.insert(norm_url) {
                continue;
            }
            hit_idx += 1;
            count += 1;
            if hit.url.starts_with("http://") || hit.url.starts_with("https://") {
                urls.push(hit.url.clone());
            }
            let date_tag = hit
                .date
                .as_deref()
                .map(|d| format!(" [{d}]"))
                .unwrap_or_default();
            let domain = extract_short_domain(&hit.url);
            let dom_tag = if domain.is_empty() {
                format!(" [{}]", hit.source_tag)
            } else {
                format!(" ({domain} · {})", hit.source_tag)
            };
            if hit.url.starts_with("http://") || hit.url.starts_with("https://") {
                lines.push(format!(
                    "[{}] {}{}{}\n    URL: {}\n    摘要: {}",
                    hit_idx,
                    truncate_chars(&hit.title, 90),
                    date_tag,
                    dom_tag,
                    hit.url,
                    truncate_chars(&hit.snippet, 280)
                ));
            } else {
                lines.push(format!(
                    "[{}] {}{}{}: {}",
                    hit_idx,
                    truncate_chars(&hit.title, 90),
                    date_tag,
                    dom_tag,
                    truncate_chars(&hit.snippet, 280)
                ));
            }
        }
    }

    let formatted = if lines.is_empty() {
        "（未检索到有效结果）".to_string()
    } else {
        let mut body = truncate_chars(&lines.join("\n"), 2800);
        body.push_str("\n[核验提示] 务必核对发布日期与对象归属；若关键数值被截断，请调用 read_webpage 精读上方 URL。");
        body
    };

    WebSearchOutput {
        provider,
        formatted_text: formatted,
        result_count: count,
        latency_ms: wall_ms,
        urls,
    }
}
