use super::bilibili::download_media_binary;
use super::registry::looks_like_mp4_or_video;
use crate::net::SafeHttpClient;

const QQ_VIDEO_MAX_BYTES: usize = 25 * 1024 * 1024;

/// 通过统一安全 HTTP 客户端拉取 QQ 小视频字节流（带 SSRF 防护与体积封顶，禁止明文 HTTP 降级泄露 rkey）。
pub(super) async fn download_qq_video_bytes(
    media_http: &SafeHttpClient,
    raw_url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let cap = max_bytes.min(QQ_VIDEO_MAX_BYTES);
    let bytes = download_media_binary(media_http, raw_url, None, cap).await?;
    if !looks_like_mp4_or_video(&bytes) {
        return Err("下载内容非有效视频文件（可能链接已失效或需鉴权）".to_string());
    }
    Ok(bytes)
}
