use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum NetError {
    #[error("无效或不安全的 URL: {0}")]
    InvalidUrl(String),
    #[error("SSRF 防护拦截禁止访问的内网/保留地址: {0}")]
    SsrfBlocked(String),
    #[error("重定向次数超限或跳转目标非法: {0}")]
    RedirectBlocked(String),
    #[error("响应体超过允许上限 ({limit} bytes)")]
    BodyTooLarge { limit: usize },
    #[error("DNS 解析失败或超时: {0}")]
    DnsFailed(String),
    #[error("HTTP 请求失败: {0}")]
    Http(#[from] reqwest::Error),
}

impl NetError {
    /// 区分安全/体积策略拒绝（禁止 fail-open 降级外部收费服务）与普通网络/反爬故障。
    pub fn is_policy_rejection(&self) -> bool {
        matches!(
            self,
            Self::InvalidUrl(_)
                | Self::SsrfBlocked(_)
                | Self::RedirectBlocked(_)
                | Self::BodyTooLarge { .. }
        )
    }
}

/// 判断给定 IP 地址是否属于回环、私有、链路本地、CGNAT、保留、文档、组播或隧道内嵌私有网段。
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4),
        IpAddr::V6(v6) => is_forbidden_ipv6(v6),
    }
}

fn is_forbidden_ipv4(v4: Ipv4Addr) -> bool {
    let oct = v4.octets();
    v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_documentation()
        || v4.is_unspecified()
        || v4.is_multicast()
        // 0.0.0.0/8 ("this host on this network")
        || oct[0] == 0
        // 100.64.0.0/10 CGNAT / Alibaba Cloud & cloud metadata carrier-grade NAT
        || (oct[0] == 100 && (64..=127).contains(&oct[1]))
        // 192.0.0.0/24 IETF protocol assignments
        || (oct[0] == 192 && oct[1] == 0 && oct[2] == 0)
        // 198.18.0.0/15 benchmarking
        || (oct[0] == 198 && (oct[1] == 18 || oct[1] == 19))
        // 240.0.0.0/4 reserved for future use
        || oct[0] >= 240
}

fn is_forbidden_ipv6(v6: Ipv6Addr) -> bool {
    if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
        return true;
    }
    // IPv4-mapped ::ffff:0:0/96
    if let Some(mapped) = v6.to_ipv4_mapped() {
        return is_forbidden_ipv4(mapped);
    }
    let seg = v6.segments();
    // IPv4-compatible ::/96 (deprecated, e.g. ::127.0.0.1)
    if seg[0] == 0 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0 {
        let embedded = Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            (seg[6] & 0xff) as u8,
            (seg[7] >> 8) as u8,
            (seg[7] & 0xff) as u8,
        );
        return is_forbidden_ipv4(embedded);
    }
    // IPv4-translated / SIIT ::ffff:0:0:0/96 (IANA non-globally-reachable)
    if seg[0] == 0
        && seg[1] == 0
        && seg[2] == 0
        && seg[3] == 0
        && seg[4] == 0xffff
        && seg[5] == 0
    {
        return true;
    }
    // Discard-Only 100::/64 (RFC 6666)
    if seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 {
        return true;
    }
    // Unique local fc00::/7
    if (seg[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // Link-local fe80::/10 & deprecated site-local fec0::/10
    if (seg[0] & 0xffc0) == 0xfe80 || (seg[0] & 0xffc0) == 0xfec0 {
        return true;
    }
    // NAT64 well-known 64:ff9b::/96 and local-use 64:ff9b:1::/48
    if seg[0] == 0x0064 && seg[1] == 0xff9b {
        return true;
    }
    // Teredo 2001::/32, Benchmarking 2001:2::/48, ORCHID/ORCHIDv2 2001:10::/28 & 2001:20::/28, Documentation 2001:db8::/32
    if seg[0] == 0x2001
        && (seg[1] == 0x0000
            || (seg[1] == 0x0002 && seg[2] == 0)
            || (seg[1] & 0xfff0) == 0x0010
            || (seg[1] & 0xfff0) == 0x0020
            || seg[1] == 0x0db8)
    {
        return true;
    }
    // 6to4 2002::/16 (check embedded IPv4 or conservatively block private embedded)
    if seg[0] == 0x2002 {
        let embedded = Ipv4Addr::new(
            (seg[1] >> 8) as u8,
            (seg[1] & 0xff) as u8,
            (seg[2] >> 8) as u8,
            (seg[2] & 0xff) as u8,
        );
        if is_forbidden_ipv4(embedded) {
            return true;
        }
    }
    false
}

/// 严格使用 WHATWG `reqwest::Url::parse` 解析并校验目标 HTTP(S) URL，杜绝手写解析器差异绕过。
pub fn parse_and_validate_http_url(raw: &str, allow_local: bool) -> Result<reqwest::Url, NetError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 {
        return Err(NetError::InvalidUrl("URL 为空或超长".to_string()));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(NetError::InvalidUrl("URL 含非法控制字符".to_string()));
    }
    // 拒绝 authority 中使用反斜杠制造解析器差异（如 https://evil.com\@127.0.0.1/）
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or("");
    let raw_authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if raw_authority.contains('\\') {
        return Err(NetError::InvalidUrl(
            "URL 主机段包含非法反斜杠".to_string(),
        ));
    }

    let parsed =
        reqwest::Url::parse(trimmed).map_err(|e| NetError::InvalidUrl(e.to_string()))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(NetError::InvalidUrl(format!(
                "仅允许 http/https 协议，拒绝 {other}"
            )));
        }
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(NetError::InvalidUrl(
            "安全策略拒绝携带明文 userinfo 的 URL".to_string(),
        ));
    }
    let host_str = parsed
        .host_str()
        .ok_or_else(|| NetError::InvalidUrl("URL 缺少主机名".to_string()))?;

    if !allow_local {
        validate_public_host(host_str)?;
    }

    Ok(parsed)
}

/// 校验主机名与字面量 IP 均不属于本机或内网保留域。
pub fn validate_public_host(host_str: &str) -> Result<(), NetError> {
    let lower = host_str.trim().trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty() {
        return Err(NetError::InvalidUrl("主机名为空".to_string()));
    }
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower.ends_with(".localdomain")
    {
        return Err(NetError::SsrfBlocked(format!("禁止访问内网域名: {lower}")));
    }
    let unbracketed = lower
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&lower);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        if is_forbidden_ip(ip) {
            return Err(NetError::SsrfBlocked(format!("禁止访问私有/保留 IP: {ip}")));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbidden_ip_covers_special_ranges() {
        assert!(is_forbidden_ip("0.0.0.1".parse().unwrap()));
        assert!(is_forbidden_ip("10.0.0.1".parse().unwrap()));
        assert!(is_forbidden_ip("100.64.0.1".parse().unwrap()));
        assert!(is_forbidden_ip("127.0.0.1".parse().unwrap()));
        assert!(is_forbidden_ip("169.254.169.254".parse().unwrap()));
        assert!(is_forbidden_ip("192.0.0.1".parse().unwrap()));
        assert!(is_forbidden_ip("198.18.0.1".parse().unwrap()));
        assert!(is_forbidden_ip("240.0.0.1".parse().unwrap()));
        assert!(is_forbidden_ip("::1".parse().unwrap()));
        assert!(is_forbidden_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(is_forbidden_ip("::ffff:0:127.0.0.1".parse().unwrap()));
        assert!(is_forbidden_ip("100::1".parse().unwrap()));
        assert!(is_forbidden_ip("2001:2::1".parse().unwrap()));
        assert!(is_forbidden_ip("2001:10::1".parse().unwrap()));
        assert!(is_forbidden_ip("2001:20::1".parse().unwrap()));
        assert!(is_forbidden_ip("::127.0.0.1".parse().unwrap()));
        assert!(is_forbidden_ip("64:ff9b::127.0.0.1".parse().unwrap()));
        assert!(is_forbidden_ip("fec0::1".parse().unwrap()));
        assert!(is_forbidden_ip("2001::1".parse().unwrap()));
        assert!(is_forbidden_ip("2002:7f00:0001::1".parse().unwrap()));
        assert!(!is_forbidden_ip("8.8.8.8".parse().unwrap()));
        assert!(!is_forbidden_ip("1.1.1.1".parse().unwrap()));
        assert!(!is_forbidden_ip("2606:4700:4700::1111".parse().unwrap()));
    }

    #[test]
    fn url_validation_blocks_backslash_and_local_hosts() {
        assert!(parse_and_validate_http_url("https://example.com\\@127.0.0.1/", false).is_err());
        assert!(parse_and_validate_http_url("http://127.0.0.1:8080/healthz", false).is_err());
        assert!(parse_and_validate_http_url("http://169.254.169.254/latest", false).is_err());
        assert!(parse_and_validate_http_url("http://metadata.internal/x", false).is_err());
        assert!(parse_and_validate_http_url("https://user:pass@example.com/", false).is_err());
        assert!(parse_and_validate_http_url("http://127.0.0.1:8080/mock", true).is_ok());
        assert!(parse_and_validate_http_url("https://example.com/news?a=1", false).is_ok());
    }
}
