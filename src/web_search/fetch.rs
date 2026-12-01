use super::html_extract::{extract_readable_html_text, slice_with_focus};
use super::tavily::{call_tavily_extract, TavilyConfig};
use super::url_guard::is_known_login_wall_domain;
use super::WebFetchOutput;
use crate::net::{read_text_truncated, NetError, SafeHttpClient};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE};
use std::time::Instant;
use tracing::{info, warn};

const WEB_FETCH_MAX_BYTES: usize = 1_500_000;
const WEB_FETCH_MAX_REDIRECTS: usize = 3;
const WEB_FETCH_MIN_DIRECT_CHARS: usize = 220;

enum DirectFetchFailure {
    /// 安全策略或二进制类型拒绝：严禁 fail-open 送给外部收费 Tavily Extract
    PolicyRejected(String),
    /// 常见反爬/网络/空壳页错误：携带重定向后的最终 URL，非登录墙站点才允许走 Tavily Extract 兜底
    Retryable {
        message: String,
        final_url: Option<String>,
    },
}

pub(super) async fn fetch_webpage_impl(
    fetch_http: &SafeHttpClient,
    api_http: &SafeHttpClient,
    tavily: Option<&TavilyConfig>,
    raw_url: &str,
    focus: Option<&str>,
    web_fetch_max_chars: usize,
) -> Result<WebFetchOutput, String> {
    let t0 = Instant::now();
    let target_url = raw_url.trim();

    let direct_res = fetch_direct_html(fetch_http, target_url).await;
    let (provider, full_text) = match direct_res {
        Ok((txt, _))
            if txt.chars().count() >= WEB_FETCH_MIN_DIRECT_CHARS
                && !looks_like_js_or_garbled_shell(&txt) =>
        {
            ("direct", txt)
        }
        Err(DirectFetchFailure::PolicyRejected(msg)) => {
            if is_known_login_wall_domain(target_url) {
                return Err(
                    "该站点受登录墙或跨境网络/DNS 限制无法直连读取（已跳过收费抽取；请改用 web_search 搜标题关键词找公开转载或摘要）"
                        .to_string(),
                );
            }
            return Err(msg);
        }
        direct_other => {
            let (fallback_text, redirected_url) = match &direct_other {
                Ok((short_txt, final_u)) => (
                    (!looks_like_js_or_garbled_shell(short_txt)).then(|| short_txt.clone()),
                    Some(final_u.clone()),
                ),
                Err(DirectFetchFailure::Retryable { final_url, .. }) => (None, final_url.clone()),
                Err(DirectFetchFailure::PolicyRejected(_)) => (None, None),
            };
            let hit_login_wall = is_known_login_wall_domain(target_url)
                || redirected_url
                    .as_deref()
                    .is_some_and(is_known_login_wall_domain);
            // 国内强登录墙站点（含短链跳转落地后）直连无正文时，不白烧付费 Tavily Extract，直接返回检索引导
            if hit_login_wall {
                if let Some(t) = fallback_text.filter(|s| s.chars().count() >= 60) {
                    ("direct", t)
                } else {
                    return Err(
                        "该站点存在登录墙或强反爬限制，直连未取到正文（已跳过收费抽取；请改用 web_search 搜标题关键词找公开转载或摘要）"
                            .to_string(),
                    );
                }
            } else if let Some(tav) = tavily.filter(|t| !t.extract_endpoint.is_empty()) {
                let extract_target = redirected_url.as_deref().unwrap_or(target_url);
                match call_tavily_extract(api_http, tav, extract_target).await {
                    Ok(ext_txt) if !ext_txt.trim().is_empty() => ("tavily_extract", ext_txt),
                    Ok(_) => {
                        if let Some(t) = fallback_text.filter(|s| s.chars().count() >= 40) {
                            ("direct", t)
                        } else {
                            return Err("网页正文为空且 Tavily Extract 未提取到内容".to_string());
                        }
                    }
                    Err(tav_err) => {
                        if let Some(t) = fallback_text.filter(|s| s.chars().count() >= 40) {
                            warn!(url = target_url, error = %tav_err, "Tavily Extract 兜底失败，回退较短直抓正文");
                            ("direct", t)
                        } else {
                            let base_err = match direct_other {
                                Err(DirectFetchFailure::Retryable { message, .. }) => message,
                                _ => "直抓正文过短".to_string(),
                            };
                            return Err(format!("{base_err}；Tavily Extract 兜底也失败：{tav_err}"));
                        }
                    }
                }
            } else if let Some(t) = fallback_text.filter(|s| !s.trim().is_empty()) {
                ("direct", t)
            } else {
                let err_msg = match direct_other {
                    Err(DirectFetchFailure::Retryable { message, .. }) => message,
                    _ => "网页正文为空".to_string(),
                };
                return Err(err_msg);
            }
        }
    };

    let sliced = slice_with_focus(&full_text, focus, web_fetch_max_chars);
    let chars = sliced.chars().count();
    let latency_ms = t0.elapsed().as_secs_f64() * 1000.0;
    info!(
        provider = provider,
        url = target_url,
        chars = chars,
        elapsed_ms = format!("{:.0}", latency_ms),
        "网页精读完成"
    );
    Ok(WebFetchOutput {
        provider,
        formatted_text: sliced,
        chars,
        latency_ms,
    })
}

async fn fetch_direct_html(
    fetch_http: &SafeHttpClient,
    initial_url: &str,
) -> Result<(String, String), DirectFetchFailure> {
    let mut headers = HeaderMap::new();
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.5"),
    );
    headers.insert(
        ACCEPT_LANGUAGE,
        HeaderValue::from_static("zh-CN,zh;q=0.9,en;q=0.8"),
    );

    let (resp, final_url) = fetch_http
        .get_with_safe_redirects(initial_url, WEB_FETCH_MAX_REDIRECTS, Some(&headers))
        .await
        .map_err(|err| {
            if err.is_policy_rejection() {
                DirectFetchFailure::PolicyRejected(err.to_string())
            } else {
                DirectFetchFailure::Retryable {
                    message: format!("直抓请求失败: {err}"),
                    final_url: None,
                }
            }
        })?;
    let final_url_str = final_url.to_string();
    if final_url_str.to_ascii_lowercase().contains("bilibili.com/video/") {
        return Err(DirectFetchFailure::PolicyRejected(
            "该短链落地为 B 站视频页，请改调 inspect_media 传入上下文里的 [媒体#M...] 编号或 BV 号直接听看音画内容"
                .to_string(),
        ));
    }

    let status = resp.status();
    if !status.is_success() {
        return Err(DirectFetchFailure::Retryable {
            message: format!("目标网页返回 HTTP {}", status.as_u16()),
            final_url: Some(final_url_str),
        });
    }
    if let Some(ct) = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        let ct_low = ct.to_ascii_lowercase();
        if ct_low.starts_with("image/")
            || ct_low.starts_with("video/")
            || ct_low.starts_with("audio/")
            || ct_low.contains("application/pdf")
            || ct_low.contains("application/octet-stream")
            || ct_low.contains("application/zip")
        {
            return Err(DirectFetchFailure::PolicyRejected(format!(
                "不支持读取二进制资源 ({ct})"
            )));
        }
    }

    let raw = read_text_truncated(resp, WEB_FETCH_MAX_BYTES)
        .await
        .map_err(|e: NetError| DirectFetchFailure::Retryable {
            message: format!("读取网页响应流失败: {e}"),
            final_url: Some(final_url_str.clone()),
        })?;

    // 将大体积 HTML 解析放到 blocking 池，避免 1.5MB 页面解析阻塞 2C2G 上的 Tokio Worker
    let extracted = tokio::task::spawn_blocking(move || extract_readable_html_text(&raw))
        .await
        .map_err(|e| DirectFetchFailure::Retryable {
            message: format!("网页解析任务中断: {e}"),
            final_url: Some(final_url_str.clone()),
        })?;
    Ok((extracted, final_url_str))
}

/// 识别 SPA JS-required 空壳页、安全验证拦截页与非 UTF-8（如 GBK）乱码页，
/// 避免超过 220 字的空壳文本被误判为直抓成功。
pub(crate) fn looks_like_js_or_garbled_shell(text: &str) -> bool {
    let mut total = 0usize;
    let mut fffd_count = 0usize;
    for ch in text.chars() {
        total += 1;
        if ch == '\u{FFFD}' {
            fffd_count += 1;
        }
    }
    if total == 0 {
        return true;
    }
    if fffd_count >= 20 || (total >= 40 && fffd_count * 20 >= total) {
        return true;
    }

    let lower = text.to_ascii_lowercase();
    if total <= 2400
        && (lower.contains("javascript is not available")
            || lower.contains("enable javascript to run this app")
            || lower.contains("you need to enable javascript")
            || text.contains("环境异常，完成验证后即可继续访问")
            || text.contains("请完成安全验证"))
    {
        return true;
    }
    if total <= 1800
        && (lower.contains("javascript is disabled")
            || lower.contains("please enable javascript")
            || lower.contains("just a moment...")
            || lower.contains("verify you are human")
            || text.contains("当前环境异常")
            || text.contains("访问过于频繁，请稍后再试"))
    {
        return true;
    }
    if total <= 600 && (text.contains("请先登录") || lower.contains("please log in")) {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v462_detects_spa_js_shell_and_gbk_garbled_pages() {
        let x_shell = format!(
            "JavaScript is not available. We've detected that JavaScript is disabled in this browser. {}",
            "Please enable JavaScript or switch to a supported browser. ".repeat(5)
        );
        assert!(x_shell.chars().count() > WEB_FETCH_MIN_DIRECT_CHARS);
        assert!(looks_like_js_or_garbled_shell(&x_shell));

        let gbk_garbled = format!("正常标题 {}", "\u{FFFD}".repeat(30));
        assert!(looks_like_js_or_garbled_shell(&gbk_garbled));

        let real_article = "英伟达官方今日发布声明，宣布最新一代 Blackwell Ultra 架构数据中心芯片全面量产，并披露完整供应链细节与合作伙伴名单。".repeat(6);
        assert!(!looks_like_js_or_garbled_shell(&real_article));
    }
}
