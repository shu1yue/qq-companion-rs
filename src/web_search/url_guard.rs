use reqwest::Url;

/// 标准化 URL 用于本轮工具白名单比对：
/// - 统一 scheme/host 小写、去掉默认端口 `:80`/`:443`、去掉 `#fragment` 与尾斜杠；
/// - 统一解码 UTF-8 路径百分号编码，避免搜索结果返回 `%E7%A2%A7...` 而模型传 UTF-8 中文路径时被白名单误拦。
pub fn normalize_url_for_allowlist(raw: &str) -> String {
    let trimmed = raw.trim();
    let is_http = trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || trimmed
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"));
    if !is_http {
        return String::new();
    }
    let normalized = match Url::parse(trimmed) {
        Ok(mut parsed) => {
            parsed.set_fragment(None);
            let default_port = match parsed.scheme() {
                "http" => Some(80),
                "https" => Some(443),
                _ => None,
            };
            if parsed.port() == default_port {
                let _ = parsed.set_port(None);
            }
            if parsed.query().is_some() {
                let kept: Vec<(String, String)> = parsed
                    .query_pairs()
                    .filter(|(k, _)| !is_tracking_query_param(k))
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
                if kept.is_empty() {
                    parsed.set_query(None);
                } else {
                    let mut ser = parsed.query_pairs_mut();
                    ser.clear();
                    for (k, v) in kept {
                        ser.append_pair(&k, &v);
                    }
                }
            }
            let s = parsed.as_str().trim_end_matches('/');
            decode_percent_utf8_lossy(s)
        }
        Err(_) => {
            let no_frag = trimmed.split('#').next().unwrap_or(trimmed).trim_end_matches('/');
            decode_percent_utf8_lossy(no_frag)
        }
    };
    normalized
}

fn is_tracking_query_param(key: &str) -> bool {
    let low = key.trim().to_ascii_lowercase();
    low.starts_with("utm_")
        || matches!(
            low.as_str(),
            "srsltid" | "fbclid" | "gclid" | "msclkid" | "spm" | "spm_id_from" | "vd_source"
        )
}

/// 从用户消息、引用摘要或群聊上下文中提取全部 `http://` / `https://` 链接（忽略 scheme 大小写）：
/// - 取两者中更靠前的偏移量；
/// - 正确保留维基百科等 URL 内部配对圆括号（如 `Rust_(编程语言)`），并在外层闭合 `)` 处停止；
/// - 剥离末尾黏连标点 `,` `.` `;` `!` `；` `！` `？` `、` `|` `》` `”` 等。
pub fn extract_http_urls_from_text(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(pos) = find_next_http_scheme(rest) {
        let candidate = &rest[pos..];
        let mut end = candidate.len();
        let mut paren_depth = 0usize;
        for (idx, c) in candidate.char_indices() {
            if c == '(' {
                paren_depth += 1;
                continue;
            }
            if c == ')' {
                if paren_depth > 0 {
                    paren_depth -= 1;
                    continue;
                }
                end = idx;
                break;
            }
            if c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\''
                        | '<'
                        | '>'
                        | '`'
                        | ']'
                        | '}'
                        | '）'
                        | '】'
                        | '」'
                        | '》'
                        | '”'
                        | '’'
                        | '，'
                        | '。'
                        | '；'
                        | '！'
                        | '？'
                        | '、'
                        | '|'
                )
            {
                end = idx;
                break;
            }
        }
        let raw_url = &candidate[..end];
        let url = raw_url.trim_end_matches([',', '.', ';', '!', '?']);
        if url.len() > 10 {
            out.push(url.to_string());
        }
        let advance = end.max(1);
        rest = &candidate[advance..];
    }
    out
}

fn find_next_http_scheme(s: &str) -> Option<usize> {
    // ASCII 小写化严格保持 UTF-8 字节长度与索引 1:1 一致
    let lower = s.to_ascii_lowercase();
    match (lower.find("http://"), lower.find("https://")) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

pub(super) fn normalize_dedup_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();
    let without_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    let without_www = without_scheme
        .strip_prefix("www.")
        .or_else(|| without_scheme.strip_prefix("m."))
        .unwrap_or(without_scheme);
    without_www
        .split("?spm_id_from=")
        .next()
        .unwrap_or(without_www)
        .to_string()
}

pub(super) fn extract_short_domain(url: &str) -> String {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    let without_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    let host = without_scheme.split('/').next().unwrap_or("");
    host.strip_prefix("www.").unwrap_or(host).to_string()
}

/// 识别强登录墙/反爬域名：直连抓取为空或仅返回验证空壳时不白烧付费 Tavily Extract，直接引导改用 `web_search` 搜转载摘要。
pub(super) fn is_known_login_wall_domain(url: &str) -> bool {
    let host = Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default();
    const LOGIN_WALL_HOSTS: [&str; 16] = [
        "zhihu.com",
        "xiaohongshu.com",
        "weibo.com",
        "weibo.cn",
        "douyin.com",
        "bbs.nga.cn",
        "toutiao.com",
        "x.com",
        "twitter.com",
        "threads.com",
        "threads.net",
        "instagram.com",
        "unsplash.com",
        "reddit.com",
        "mp.weixin.qq.com",
        "tieba.baidu.com",
    ];
    LOGIN_WALL_HOSTS
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

fn decode_percent_utf8_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                let b = (h << 4) | l;
                // 仅解码非保留字节（如 UTF-8 汉字高位字节），保留 `%2F`/`%3F` 等结构分隔符编码
                if b >= 0x80 {
                    decoded.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(decoded).unwrap_or_else(|_| input.to_string())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_https_before_http_and_strips_trailing_punct() {
        let text = "先看 https://nvidianews.nvidia.com/news/abc. 再看 http://example.com/old, 完了";
        let urls = extract_http_urls_from_text(text);
        assert_eq!(
            urls,
            vec![
                "https://nvidianews.nvidia.com/news/abc",
                "http://example.com/old"
            ]
        );
    }

    #[test]
    fn normalizes_host_case_default_port_and_utf8_percent_encoding() {
        let a = normalize_url_for_allowlist("HTTPS://Wiki.BiliGame.com:443/blhx/%E7%A2%A7%E8%93%9D#top");
        let b = normalize_url_for_allowlist("https://wiki.biligame.com/blhx/碧蓝/");
        assert_eq!(a, b);
    }

    #[test]
    fn v462_case_insensitive_scheme_balanced_parens_and_login_walls() {
        let text = "参考 (Https://zh.wikipedia.org/wiki/Rust_(编程语言)) 以及 HTTPS://Example.COM/Path.";
        let urls = extract_http_urls_from_text(text);
        assert_eq!(
            urls,
            vec![
                "Https://zh.wikipedia.org/wiki/Rust_(编程语言)",
                "HTTPS://Example.COM/Path"
            ]
        );
        assert!(is_known_login_wall_domain("https://x.com/nvidia/status/123"));
        assert!(is_known_login_wall_domain("https://www.reddit.com/r/Gunpla/comments/123"));
        assert!(is_known_login_wall_domain("https://mp.weixin.qq.com/s/abc"));
        assert!(is_known_login_wall_domain("https://tieba.baidu.com/p/999"));
        assert!(is_known_login_wall_domain("https://www.threads.com/@user/post/abc"));
        assert!(is_known_login_wall_domain("https://www.threads.net/@user/post/abc"));
        assert!(is_known_login_wall_domain("https://www.instagram.com/p/xyz"));
        assert!(is_known_login_wall_domain("https://unsplash.com/photos/123"));
    }

    #[test]
    fn strips_tracking_query_params_without_dropping_real_params() {
        let with_track = normalize_url_for_allowlist(
            "https://shop.example.com/products/frame?srsltid=AY6E960abc&utm_source=google&id=42",
        );
        let clean = normalize_url_for_allowlist("https://shop.example.com/products/frame?id=42");
        assert_eq!(with_track, clean);
        assert_eq!(
            normalize_url_for_allowlist("https://example.com/item?srsltid=XYZ"),
            "https://example.com/item"
        );
        assert_ne!(
            normalize_url_for_allowlist("https://example.com/watch?v=aaa"),
            normalize_url_for_allowlist("https://example.com/watch?v=bbb")
        );
    }
}
