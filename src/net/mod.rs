pub mod ssrf;

pub use ssrf::{is_forbidden_ip, parse_and_validate_http_url, validate_public_host, NetError};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::HeaderMap;
use reqwest::{Client, Response, Url};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

const DNS_LOOKUP_TIMEOUT: Duration = Duration::from_secs(4);
const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 建连期 DNS-pinned 防 SSRF 解析器：
/// 直接拦截所有解析出私有/回环/保留 IP 的域名并把验证通过的 `SocketAddr` 绑定给底层连接，彻底消灭 DNS Rebinding TOCTOU。
#[derive(Debug, Default)]
struct SafePublicDnsResolver;

impl Resolve for SafePublicDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            if let Err(err) = validate_public_host(&host) {
                return Err(Box::new(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    err.to_string(),
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            let lookup = tokio::time::timeout(
                DNS_LOOKUP_TIMEOUT,
                tokio::net::lookup_host((host.as_str(), 0)),
            )
            .await
            .map_err(|_| {
                Box::new(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("DNS lookup timed out for {host}"),
                )) as Box<dyn std::error::Error + Send + Sync>
            })?
            .map_err(|e| {
                Box::new(io::Error::other(format!(
                    "DNS lookup failed for {host}: {e}"
                ))) as Box<dyn std::error::Error + Send + Sync>
            })?;

            let mut safe_addrs: Vec<SocketAddr> = Vec::new();
            for addr in lookup {
                if is_forbidden_ip(addr.ip()) {
                    return Err(Box::new(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("SSRF blocked resolved IP {} for {}", addr.ip(), host),
                    )) as Box<dyn std::error::Error + Send + Sync>);
                }
                safe_addrs.push(addr);
            }
            if safe_addrs.is_empty() {
                return Err(Box::new(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("DNS returned no addresses for {host}"),
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            let iter: Addrs = Box::new(safe_addrs.into_iter());
            Ok(iter)
        })
    }
}

/// 全站统一安全 HTTP 客户端底座。
/// 禁止业务模块私自 `reqwest::Client::new()`；外部不可信链接强制走 `new_public`，
/// 受管理员 `.env` 配置的受信任 API 端点走 `new_endpoint`（仍强制超时与有界响应读取）。
#[derive(Clone)]
pub struct SafeHttpClient {
    inner: Client,
    allow_local: bool,
}

impl SafeHttpClient {
    /// 面向不可信公网 URL（网页精读、QQ 图片/视频、B 站拉流/短链、外部查梗站点）：
    /// 强制 DNS-pinned SSRF 防护、`.no_proxy()` 防环境变量代理绕过、关闭自动重定向改由逐跳安全校验。
    pub fn new_public(
        timeout: Duration,
        connect_timeout: Duration,
        user_agent: Option<&str>,
    ) -> Result<Self, NetError> {
        let client = Client::builder()
            .timeout(timeout)
            .connect_timeout(connect_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .dns_resolver(Arc::new(SafePublicDnsResolver))
            .user_agent(user_agent.unwrap_or(DEFAULT_USER_AGENT))
            .build()?;
        Ok(Self {
            inner: client,
            allow_local: false,
        })
    }

    /// 面向管理员配置的受信任 API 端点（DashScope / Serper / Tavily / AnySearch / Jev / TTS / OSS），
    /// 允许测试环境访问 `127.0.0.1` mock server，仍关闭自动重定向并强制超时。
    pub fn new_endpoint(
        timeout: Duration,
        connect_timeout: Duration,
        user_agent: Option<&str>,
    ) -> Result<Self, NetError> {
        let mut builder = Client::builder()
            .timeout(timeout)
            .connect_timeout(connect_timeout)
            .redirect(reqwest::redirect::Policy::none());
        if let Some(ua) = user_agent {
            builder = builder.user_agent(ua);
        }
        Ok(Self {
            inner: builder.build()?,
            allow_local: true,
        })
    }

    /// 供测试或受信任配置域名显式构建允许本机回环的抓取客户端（生产路径不可调用）。
    pub fn new_with_local_policy(
        timeout: Duration,
        connect_timeout: Duration,
        allow_local: bool,
        user_agent: Option<&str>,
    ) -> Result<Self, NetError> {
        if allow_local {
            Self::new_endpoint(timeout, connect_timeout, user_agent)
        } else {
            Self::new_public(timeout, connect_timeout, user_agent)
        }
    }

    pub fn raw(&self) -> &Client {
        &self.inner
    }

    pub fn post(&self, url: &str) -> reqwest::RequestBuilder {
        self.inner.post(url)
    }

    pub fn get(&self, url: &str) -> reqwest::RequestBuilder {
        self.inner.get(url)
    }

    pub fn allow_local(&self) -> bool {
        self.allow_local
    }

    /// 发起 GET 请求并手工校验每一跳 3xx 重定向（支持 `Url::join` 相对路径与大小写协议，每跳必验 SSRF、
    /// 禁止 HTTPS -> HTTP 协议降级，且跨域跳时自动剥离 Authorization / Proxy-Authorization / Cookie 敏感头）。
    pub async fn get_with_safe_redirects(
        &self,
        initial_url: &str,
        max_redirects: usize,
        headers: Option<&HeaderMap>,
    ) -> Result<(Response, Url), NetError> {
        let mut current = parse_and_validate_http_url(initial_url, self.allow_local)?;
        let initial_origin = url_origin_key(&current);
        let mut current_headers = headers.cloned();

        for hop in 0..=max_redirects {
            let mut req = self.inner.get(current.clone());
            if let Some(hdrs) = current_headers.as_ref() {
                req = req.headers(hdrs.clone());
            }
            let resp = req.send().await.map_err(classify_reqwest_err)?;
            let status = resp.status();
            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                if hop == max_redirects {
                    return Err(NetError::RedirectBlocked(format!(
                        "重定向超过上限 ({max_redirects} 跳)"
                    )));
                }
                let loc = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| NetError::RedirectBlocked("3xx 响应缺少 Location 头".into()))?;
                let next_url = current
                    .join(loc)
                    .map_err(|e| NetError::RedirectBlocked(format!("无法解析重定向目标: {e}")))?;
                if current.scheme() == "https" && next_url.scheme() == "http" {
                    return Err(NetError::RedirectBlocked(
                        "安全策略禁止 HTTPS 降级重定向到 HTTP".into(),
                    ));
                }
                let validated = parse_and_validate_http_url(next_url.as_str(), self.allow_local)?;
                if url_origin_key(&validated) != initial_origin {
                    if let Some(hdrs) = current_headers.as_mut() {
                        hdrs.remove(reqwest::header::AUTHORIZATION);
                        hdrs.remove(reqwest::header::PROXY_AUTHORIZATION);
                        hdrs.remove(reqwest::header::COOKIE);
                    }
                }
                current = validated;
                continue;
            }
            return Ok((resp, current));
        }

        Err(NetError::RedirectBlocked("重定向循环终止".into()))
    }
}

fn url_origin_key(url: &Url) -> (String, String, Option<u16>) {
    (
        url.scheme().to_ascii_lowercase(),
        url.host_str().unwrap_or("").to_ascii_lowercase(),
        url.port_or_known_default(),
    )
}

fn classify_reqwest_err(err: reqwest::Error) -> NetError {
    let msg = format!("{err:?}");
    if msg.contains("SSRF blocked") || msg.contains("PermissionDenied") {
        NetError::SsrfBlocked(err.to_string())
    } else if msg.contains("DNS lookup") {
        NetError::DnsFailed(err.to_string())
    } else {
        NetError::Http(err)
    }
}

/// 有界流式读取响应字节：
/// - 提前校验 `Content-Length`；
/// - 预分配合理容量减少 2C2G 多次 realloc 堆峰；
/// - 中途发生任何流错误立即返回 `Err`（杜绝静默接收残缺图片/截断内容）。
pub async fn read_bytes_limited(mut resp: Response, max_bytes: usize) -> Result<Vec<u8>, NetError> {
    if max_bytes == 0 {
        return Err(NetError::BodyTooLarge { limit: 0 });
    }
    if let Some(cl) = resp.content_length() {
        if cl > max_bytes as u64 {
            return Err(NetError::BodyTooLarge { limit: max_bytes });
        }
    }
    let init_cap = resp
        .content_length()
        .map(|cl| (cl as usize).min(max_bytes).min(4 * 1024 * 1024))
        .unwrap_or(0);
    let mut buf = Vec::with_capacity(init_cap);
    while let Some(chunk) = resp.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(NetError::BodyTooLarge { limit: max_bytes });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// 有界流式读取文本：超过 `max_bytes` 时截断安全返回（适用于超大 HTML 网页精读，防止 1.5MB+ 页面被全拒）。
pub async fn read_text_truncated(mut resp: Response, max_bytes: usize) -> Result<String, NetError> {
    let cap = max_bytes.max(1);
    let init_cap = resp
        .content_length()
        .map(|cl| (cl as usize).min(cap).min(256 * 1024))
        .unwrap_or(0);
    let mut buf = Vec::with_capacity(init_cap);
    while let Some(chunk) = resp.chunk().await? {
        let remaining = cap.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        if chunk.len() <= remaining {
            buf.extend_from_slice(&chunk);
        } else {
            buf.extend_from_slice(&chunk[..remaining]);
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// 有界严格读取 UTF-8 文本（用于 JSON API / 词条接口，超限直接拒收）。
pub async fn read_text_strict_limited(resp: Response, max_bytes: usize) -> Result<String, NetError> {
    let bytes = read_bytes_limited(resp, max_bytes).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
