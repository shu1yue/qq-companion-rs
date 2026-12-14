use crate::models::MediaAttachment;
use crate::net::{read_bytes_limited, NetError, SafeHttpClient};
use crate::ws::WsHub;
use sha2::{Digest, Sha256};
use std::time::Duration;
use tracing::warn;

#[derive(Debug, Clone)]
pub struct ResolvedImage {
    pub data_uri: String,
    pub mime: &'static str,
    pub byte_len: usize,
    pub is_sticker: bool,
    /// 图片规范 Base64 载荷的 SHA-256 十六进制指纹（用于群聊随机晒图复读去重冷却）。
    pub sha256: String,
    /// 原始可访问图片 URL（仅驻留内存供 `reverse_image_search` 以图搜图调用，绝不写进提示词或日志防泄露 rkey）。
    pub source_url: Option<String>,
    /// 多图回溯时的简短来源标注（如 `18:26:31 阿明发`），用于帮模型区分 `[图#1]` / `[图#2]`。
    pub label: Option<String>,
}

fn sha256_hex_b64(b64: &str) -> String {
    let mut hasher = Sha256::new();
    if b64.bytes().any(|b| b.is_ascii_whitespace()) {
        for chunk in b64.split_ascii_whitespace() {
            hasher.update(chunk.as_bytes());
        }
    } else {
        hasher.update(b64.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// 根据图片文件头魔数识别真实 MIME 类型（同时天然过滤掉 403/404 HTML 错误页）
pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.len() >= 3 && bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        Some("image/gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.len() >= 2 && bytes.starts_with(b"BM") {
        Some("image/bmp")
    } else {
        None
    }
}

#[derive(Debug)]
enum ImageDownloadOutcome {
    Ok(ResolvedImage),
    /// 图片本身超过大小上限（严禁再向 NapCat `get_image` 回源，避免超大 base64 震断 WS 连接）。
    TooLarge,
    Failed,
}

/// 纯内存安全解析图片附件并转换为 `data:image/...;base64,...` URI：
/// - 强制走 `SafeHttpClient`（DNS-pinned 防 SSRF + 手工逐跳重定向 + 有界流式读取）；
/// - 杜绝非 TLS 报错明文 `http://` 降级泄露 rkey；
/// - 杜绝流中途出错静默接收残缺图片；
/// - 命中体积超限时立刻短路放弃，绝不跌落 NapCat `get_image` 回源震断反向 WS。
pub async fn resolve_image_attachment(
    http: &SafeHttpClient,
    ws_hub: &WsHub,
    att: &MediaAttachment,
    max_bytes: usize,
    ws_timeout: Duration,
) -> Option<ResolvedImage> {
    if let Some(raw_url) = att.url.as_deref() {
        if raw_url.starts_with("http://") || raw_url.starts_with("https://") {
            match download_image_bytes(http, raw_url, max_bytes).await {
                ImageDownloadOutcome::Ok(mut img) => {
                    img.is_sticker = att.is_sticker;
                    return Some(img);
                }
                ImageDownloadOutcome::TooLarge => return None,
                ImageDownloadOutcome::Failed => {}
            }
        }
    }

    if let Some(file_id) = att.file.as_deref().filter(|s| !s.is_empty()) {
        match ws_hub.get_image_info(file_id, ws_timeout).await {
            Ok(Some(data)) => {
                let fresh_http_url = data
                    .get("url")
                    .and_then(|v| v.as_str())
                    .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
                    .map(str::to_string);
                if let Some(mut img) = decode_napcat_base64_image(&data, max_bytes, att.is_sticker) {
                    img.source_url = fresh_http_url.or_else(|| {
                        att.url
                            .as_deref()
                            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
                            .map(str::to_string)
                    });
                    return Some(img);
                }
                if let Some(fresh_url) = fresh_http_url.as_deref() {
                    if let ImageDownloadOutcome::Ok(mut img) =
                        download_image_bytes(http, fresh_url, max_bytes).await
                    {
                        img.is_sticker = att.is_sticker;
                        return Some(img);
                    }
                }
            }
            Ok(None) => {}
            Err(err) => {
                warn!(error = %err, "通过 NapCat get_image 回源获取图片信息失败");
            }
        }
    }

    None
}

fn decode_napcat_base64_image(
    data: &serde_json::Value,
    max_bytes: usize,
    is_sticker: bool,
) -> Option<ResolvedImage> {
    let clean_b64 = data
        .get("base64")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let approx_bytes = clean_b64.len() * 3 / 4;
    if approx_bytes > max_bytes {
        warn!(
            approx_bytes = approx_bytes,
            max_bytes = max_bytes,
            "NapCat 返回的图片超过大小上限，已跳过"
        );
        return None;
    }
    if !clean_b64.is_ascii() {
        warn!("NapCat 返回的 base64 含非 ASCII 字符，已跳过");
        return None;
    }
    let prefix_end = clean_b64.len().min(32);
    let prefix_aligned = prefix_end - (prefix_end % 4);
    if prefix_aligned < 4 {
        return None;
    }
    let head_bytes = base64_decode_prefix(&clean_b64[..prefix_aligned])?;
    let mime = sniff_image_mime(&head_bytes)?;
    let sha256 = sha256_hex_b64(clean_b64);
    Some(ResolvedImage {
        data_uri: format!("data:{mime};base64,{clean_b64}"),
        mime,
        byte_len: approx_bytes,
        is_sticker,
        sha256,
        source_url: None,
        label: None,
    })
}

async fn download_image_bytes(
    http: &SafeHttpClient,
    url: &str,
    max_bytes: usize,
) -> ImageDownloadOutcome {
    let (resp, _) = match http.get_with_safe_redirects(url, 3, None).await {
        Ok(pair) => pair,
        Err(err) => {
            warn!(error = %err, "安全下载 QQ 图片失败");
            return ImageDownloadOutcome::Failed;
        }
    };
    if !resp.status().is_success() {
        warn!(status = resp.status().as_u16(), "下载 QQ 图片返回非 200 状态码");
        return ImageDownloadOutcome::Failed;
    }
    let buf = match read_bytes_limited(resp, max_bytes).await {
        Ok(b) if !b.is_empty() => b,
        Ok(_) => return ImageDownloadOutcome::Failed,
        Err(NetError::BodyTooLarge { limit }) => {
            warn!(max_bytes = limit, "QQ 图片超过大小上限，已中止下载且跳过 get_image 回源");
            return ImageDownloadOutcome::TooLarge;
        }
        Err(err) => {
            warn!(error = %err, "QQ 图片流式读取中断，已拒绝残缺数据");
            return ImageDownloadOutcome::Failed;
        }
    };

    let Some(mime) = sniff_image_mime(&buf) else {
        return ImageDownloadOutcome::Failed;
    };
    let b64 = base64_encode(&buf);
    let sha256 = sha256_hex_b64(&b64);
    ImageDownloadOutcome::Ok(ResolvedImage {
        data_uri: format!("data:{mime};base64,{b64}"),
        mime,
        byte_len: buf.len(),
        is_sticker: false,
        sha256,
        source_url: Some(url.to_string()),
        label: None,
    })
}

/// 标准 RFC 4648 Base64 编码（零外部 crate 依赖）
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(TABLE[((triple >> 18) & 0x3F) as usize]);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize]);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize]);
        } else {
            out.push(b'=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize]);
        } else {
            out.push(b'=');
        }
    }
    String::from_utf8(out).expect("base64 output is valid ascii")
}

fn base64_decode_prefix(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let c = if chunk[2] == b'=' { 0 } else { val(chunk[2])? };
        let d = if chunk[3] == b'=' { 0 } else { val(chunk[3])? };
        let triple = ((a as u32) << 18) | ((b as u32) << 12) | ((c as u32) << 6) | (d as u32);
        out.push(((triple >> 16) & 0xFF) as u8);
        if chunk[2] != b'=' {
            out.push(((triple >> 8) & 0xFF) as u8);
        }
        if chunk[3] != b'=' {
            out.push((triple & 0xFF) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decode_napcat_base64_rejects_non_ascii_without_panic() {
        let bad = json!({ "base64": "文件拉取失败：图片已过期无法获取本地缓存数据" });
        assert!(decode_napcat_base64_image(&bad, 1024 * 1024, false).is_none());
        let short = json!({ "base64": "ab" });
        assert!(decode_napcat_base64_image(&short, 1024 * 1024, false).is_none());
    }

    #[tokio::test]
    async fn oversized_image_short_circuits_without_ws_get_image_fallback() {
        use axum::{routing::get, Router};
        use tokio::net::TcpListener;
        use tokio::sync::mpsc;

        let big_png = {
            let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
            v.resize(2048, 0xAB);
            v
        };
        let app = Router::new().route(
            "/big.png",
            get(move || {
                let body = big_png.clone();
                async move { body }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let http = SafeHttpClient::new_with_local_policy(
            Duration::from_secs(3),
            Duration::from_secs(5),
            true,
            None,
        )
        .unwrap();
        let ws_hub = WsHub::new();
        let (tx, mut rx) = mpsc::channel(4);
        let (_conn_id, _kick_rx) = ws_hub.register_connection(tx, 1);

        let att = MediaAttachment {
            kind: crate::models::MediaKind::Image,
            url: Some(format!("http://{addr}/big.png")),
            file: Some("big_file_id.png".to_string()),
            is_sticker: false,
        };
        let res = resolve_image_attachment(&http, &ws_hub, &att, 512, Duration::from_millis(300))
            .await;
        assert!(res.is_none(), "超限图片必须直接跳过");
        assert!(
            rx.try_recv().is_err(),
            "命中 BodyTooLarge 后严禁再向 NapCat 发送 get_image 回源请求"
        );
    }
}
