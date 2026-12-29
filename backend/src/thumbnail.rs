use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use tokio::fs::OpenOptions;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tracing::{debug, info, warn};
use url::{Host, Url};
use uuid::Uuid;

use crate::domain::{validate_cover_image, MAX_COVER_IMAGE_LEN};
use crate::gemini::{
    fetch_https_pinned, is_blocked_hostname, is_blocked_ip, sanitize_cover_timestamp_seconds,
    AiError, TemporaryMedia,
};
use crate::instagram::{
    build_instagram_embed_url, is_allowed_instagram_html_url, is_instagram_https_permalink,
    is_meta_media_cdn_host,
};

const DEFAULT_FFMPEG_BIN: &str = "ffmpeg";
const DEFAULT_FFMPEG_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_MAX_CONCURRENT_EXTRACTIONS: usize = 1;
pub const OG_HTML_MAX_BYTES: usize = 2 * 1024 * 1024;
const OG_IMAGE_MAX_BYTES: usize = 5 * 1024 * 1024;
const OG_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const OG_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const OG_USER_AGENT: &str = "facebookexternalhit/1.1";
pub const EMBED_HTML_MAX_BYTES: usize = 2 * 1024 * 1024;
const EMBED_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const EMBED_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const EMBED_USER_AGENT: &str = "facebookexternalhit/1.1";
const MAX_EMBED_VIDEO_URL_RAW_LEN: usize = 8 * 1024;
#[derive(Debug, Clone, Copy)]
struct FrameProfile {
    max_width: u32,
    max_height: u32,
    jpeg_quality: u8,
}

const PRIMARY_PROFILE: FrameProfile = FrameProfile {
    max_width: 720,
    max_height: 1280,
    jpeg_quality: 5,
};
const FALLBACK_PROFILE: FrameProfile = FrameProfile {
    max_width: 480,
    max_height: 854,
    jpeg_quality: 9,
};
/// Safety upper bound for raw ffmpeg stdout before base64 encoding.
const MAX_RAW_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
/// Upper bound for retained ffmpeg stderr diagnostics (excess is drained to avoid pipe stalls).
const MAX_STDERR_BYTES: usize = 16 * 1024;
/// Upper bound on decoded pixels per frame (16 MP) to defend 512MiB containers against decompression bombs.
const MAX_DECODE_PIXELS: &str = "16777216";
const VIDEO_FORMAT_WHITELIST: &str =
    "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,mpeg,mpegts,avi,ogg,flv";
const IMAGE_FORMAT_WHITELIST: &str = "image2,jpeg_pipe,png_pipe,webp_pipe,gif,gif_pipe,mjpeg";
const FALLBACK_SEEK_SECONDS: [f64; 2] = [1.0, 0.0];
const SEEK_DEDUP_EPSILON: f64 = 0.05;

/// Extracts a lightweight JPEG `data:image/jpeg;base64,...` cover thumbnail from ephemeral media.
/// Implementations are strictly best-effort and must return `None` rather than failing recipe persistence.
#[async_trait]
pub trait ThumbnailExtractor: Send + Sync {
    async fn extract_cover_image(
        &self,
        media: &TemporaryMedia,
        hint_seconds: Option<f64>,
    ) -> Option<String>;
}

/// No-op thumbnail extractor used when `AUTO_COVER_THUMBNAIL=false` or in tests without media extraction.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopThumbnailExtractor;

#[async_trait]
impl ThumbnailExtractor for NoopThumbnailExtractor {
    async fn extract_cover_image(
        &self,
        _media: &TemporaryMedia,
        _hint_seconds: Option<f64>,
    ) -> Option<String> {
        None
    }
}

#[derive(Debug)]
enum FrameAttempt {
    Extracted(Vec<u8>),
    /// Candidate timestamp yielded no valid frame (e.g. seek past EOF); try next fallback timestamp.
    RetryableMiss,
    /// Unrecoverable error (spawn failure, timeout, I/O failure, excessive output); stop retrying immediately.
    Fatal,
}

/// Production thumbnail extractor backed by `ffmpeg`.
#[derive(Debug, Clone)]
pub struct FfmpegThumbnailExtractor {
    ffmpeg_bin: String,
    timeout: Duration,
    total_timeout: Duration,
    temp_dir: Option<PathBuf>,
    concurrency: Arc<Semaphore>,
}

impl Default for FfmpegThumbnailExtractor {
    fn default() -> Self {
        Self::new()
    }
}

impl FfmpegThumbnailExtractor {
    pub fn new() -> Self {
        Self {
            ffmpeg_bin: DEFAULT_FFMPEG_BIN.to_string(),
            timeout: DEFAULT_FFMPEG_TIMEOUT,
            total_timeout: DEFAULT_TOTAL_TIMEOUT,
            temp_dir: None,
            concurrency: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_EXTRACTIONS)),
        }
    }

    pub fn with_binary_and_timeout(ffmpeg_bin: impl Into<String>, timeout: Duration) -> Self {
        let total_timeout = timeout.saturating_mul(2).max(timeout);
        Self {
            ffmpeg_bin: ffmpeg_bin.into(),
            timeout,
            total_timeout,
            temp_dir: None,
            concurrency: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_EXTRACTIONS)),
        }
    }

    pub fn with_temp_dir(mut self, temp_dir: PathBuf) -> Self {
        self.temp_dir = Some(temp_dir);
        self
    }

    fn resolve_temp_dir(&self) -> PathBuf {
        self.temp_dir.clone().unwrap_or_else(std::env::temp_dir)
    }

    async fn write_temp_file(
        &self,
        bytes: &[u8],
        extension: &str,
    ) -> Result<TempMediaFile, std::io::Error> {
        let path =
            self.resolve_temp_dir()
                .join(format!("magician-thumb-{}{}", Uuid::new_v4(), extension));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            opts.mode(0o600);
        }

        let mut file = opts.open(&path).await?;
        let guard = TempMediaFile::new(path);
        file.write_all(bytes).await?;
        file.flush().await?;
        drop(file);

        Ok(guard)
    }

    async fn run_ffmpeg_frame(
        &self,
        input_path: &Path,
        media_kind: ThumbnailMediaKind,
        seek_seconds: Option<f64>,
        profile: FrameProfile,
        deadline: Instant,
    ) -> FrameAttempt {
        let Some(remaining) = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            warn!(
                seek_seconds = ?seek_seconds,
                "thumbnail extraction total deadline exceeded before spawning ffmpeg"
            );
            return FrameAttempt::Fatal;
        };
        let step_timeout = self.timeout.min(remaining);

        let format_whitelist = match media_kind {
            ThumbnailMediaKind::Video => VIDEO_FORMAT_WHITELIST,
            ThumbnailMediaKind::Image => IMAGE_FORMAT_WHITELIST,
        };

        let mut cmd = Command::new(&self.ffmpeg_bin);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        cmd.args([
            "-nostdin",
            "-v",
            "error",
            "-threads",
            "1",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            format_whitelist,
            "-max_pixels",
            MAX_DECODE_PIXELS,
        ]);
        if let Some(sec) = seek_seconds {
            cmd.arg("-ss").arg(format!("{sec:.3}"));
        }
        let filter = format!(
            "scale='min({},iw)':'min({},ih)':force_original_aspect_ratio=decrease,scale='max(2,trunc(iw/2)*2)':'max(2,trunc(ih/2)*2)',format=yuvj420p",
            profile.max_width, profile.max_height
        );
        cmd.arg("-i").arg(input_path).args([
            "-an",
            "-sn",
            "-dn",
            "-frames:v",
            "1",
            "-vf",
            &filter,
            "-q:v",
            &profile.jpeg_quality.to_string(),
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "pipe:1",
        ]);

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                warn!(
                    ffmpeg_bin = %self.ffmpeg_bin,
                    error = %err,
                    "failed to spawn ffmpeg for cover thumbnail extraction"
                );
                return FrameAttempt::Fatal;
            }
        };

        let Some(stdout) = child.stdout.take() else {
            warn!("ffmpeg stdout pipe was unexpectedly unavailable");
            let _ = child.start_kill();
            return FrameAttempt::Fatal;
        };
        let Some(stderr) = child.stderr.take() else {
            warn!("ffmpeg stderr pipe was unexpectedly unavailable");
            let _ = child.start_kill();
            return FrameAttempt::Fatal;
        };

        let io_and_wait = async {
            let stdout_fut = read_bounded_strict(stdout, MAX_RAW_OUTPUT_BYTES);
            let stderr_fut = read_bounded_drain(stderr, MAX_STDERR_BYTES);
            let wait_fut = child.wait();
            tokio::join!(stdout_fut, stderr_fut, wait_fut)
        };

        let (stdout_res, stderr_res, status_res) =
            match tokio::time::timeout(step_timeout, io_and_wait).await {
                Ok(res) => res,
                Err(_) => {
                    let _ = child.start_kill();
                    warn!(
                        timeout_ms = step_timeout.as_millis() as u64,
                        seek_seconds = ?seek_seconds,
                        "ffmpeg thumbnail extraction timed out"
                    );
                    return FrameAttempt::Fatal;
                }
            };

        let stderr_bytes = stderr_res.unwrap_or_default();

        let status = match status_res {
            Ok(status) => status,
            Err(err) => {
                warn!(
                    error = %err,
                    "failed waiting for ffmpeg thumbnail extraction process"
                );
                return FrameAttempt::Fatal;
            }
        };

        let stdout_bytes = match stdout_res {
            Ok(BoundedRead::WithinLimit(bytes)) => bytes,
            Ok(BoundedRead::ExceededLimit) => {
                warn!(
                    max_bytes = MAX_RAW_OUTPUT_BYTES,
                    "ffmpeg thumbnail output exceeded raw safety limit"
                );
                return FrameAttempt::Fatal;
            }
            Err(err) => {
                warn!(
                    error = %err,
                    "failed reading ffmpeg stdout for thumbnail extraction"
                );
                return FrameAttempt::Fatal;
            }
        };

        if !status.success() {
            let stderr_text = String::from_utf8_lossy(&stderr_bytes);
            warn!(
                status = %status,
                seek_seconds = ?seek_seconds,
                stderr = %truncate_log(stderr_text.trim(), 240),
                "ffmpeg thumbnail extraction exited with non-zero status"
            );
            return FrameAttempt::RetryableMiss;
        }

        if stdout_bytes.is_empty() {
            debug!(
                seek_seconds = ?seek_seconds,
                "ffmpeg produced empty output for thumbnail candidate"
            );
            return FrameAttempt::RetryableMiss;
        }

        if !is_jpeg_bytes(&stdout_bytes) {
            warn!(
                bytes = stdout_bytes.len(),
                "ffmpeg thumbnail output did not have JPEG magic header"
            );
            return FrameAttempt::RetryableMiss;
        }

        FrameAttempt::Extracted(stdout_bytes)
    }

    async fn finalize_or_recompress(
        &self,
        input_path: &Path,
        media_kind: ThumbnailMediaKind,
        seek_seconds: Option<f64>,
        primary_jpeg: Vec<u8>,
        deadline: Instant,
    ) -> Option<String> {
        let primary_data_url = encode_jpeg_data_url(&primary_jpeg);
        let candidate = if primary_data_url.len() <= MAX_COVER_IMAGE_LEN {
            primary_data_url
        } else {
            debug!(
                primary_len = primary_data_url.len(),
                max_len = MAX_COVER_IMAGE_LEN,
                "primary cover thumbnail exceeded size limit; recompressing at 480px"
            );
            let FrameAttempt::Extracted(smaller) = self
                .run_ffmpeg_frame(
                    input_path,
                    media_kind,
                    seek_seconds,
                    FALLBACK_PROFILE,
                    deadline,
                )
                .await
            else {
                return None;
            };
            encode_jpeg_data_url(&smaller)
        };

        match validate_cover_image(&candidate) {
            Ok(valid) => Some(valid),
            Err(err) => {
                warn!(
                    len = candidate.len(),
                    error = %err,
                    "extracted cover thumbnail failed domain validation"
                );
                None
            }
        }
    }
}

#[async_trait]
impl ThumbnailExtractor for FfmpegThumbnailExtractor {
    async fn extract_cover_image(
        &self,
        media: &TemporaryMedia,
        hint_seconds: Option<f64>,
    ) -> Option<String> {
        if media.bytes.is_empty() {
            return None;
        }

        let Some(media_kind) = classify_media_mime(&media.mime_type) else {
            debug!(
                mime_type = %media.mime_type,
                "skipping cover thumbnail extraction for unsupported MIME type"
            );
            return None;
        };

        let deadline = Instant::now() + self.total_timeout;

        let Ok(permit_res) = tokio::time::timeout_at(deadline, self.concurrency.acquire()).await
        else {
            warn!("timed out waiting for thumbnail extraction concurrency permit");
            return None;
        };
        let Ok(_permit) = permit_res else {
            warn!("thumbnail extraction concurrency semaphore closed");
            return None;
        };

        let ext = safe_extension_for_mime(&media.mime_type, media_kind);
        let temp_file = match self.write_temp_file(&media.bytes, ext).await {
            Ok(file) => file,
            Err(err) => {
                warn!(
                    error = %err,
                    "failed to write temporary media file for cover thumbnail extraction"
                );
                return None;
            }
        };

        let result = match media_kind {
            ThumbnailMediaKind::Video => {
                let candidates = build_seek_candidates(hint_seconds);
                let mut extracted = None;
                for sec in candidates {
                    match self
                        .run_ffmpeg_frame(
                            temp_file.path(),
                            media_kind,
                            Some(sec),
                            PRIMARY_PROFILE,
                            deadline,
                        )
                        .await
                    {
                        FrameAttempt::Extracted(jpeg) => {
                            extracted = self
                                .finalize_or_recompress(
                                    temp_file.path(),
                                    media_kind,
                                    Some(sec),
                                    jpeg,
                                    deadline,
                                )
                                .await;
                            break;
                        }
                        FrameAttempt::RetryableMiss => continue,
                        FrameAttempt::Fatal => break,
                    }
                }
                if extracted.is_none() {
                    warn!(
                        mime_type = %media.mime_type,
                        hint_seconds = ?hint_seconds,
                        "failed to extract any cover frame from video media"
                    );
                }
                extracted
            }
            ThumbnailMediaKind::Image => match self
                .run_ffmpeg_frame(
                    temp_file.path(),
                    media_kind,
                    None,
                    PRIMARY_PROFILE,
                    deadline,
                )
                .await
            {
                FrameAttempt::Extracted(jpeg) => {
                    self.finalize_or_recompress(temp_file.path(), media_kind, None, jpeg, deadline)
                        .await
                }
                FrameAttempt::RetryableMiss | FrameAttempt::Fatal => None,
            },
        };

        temp_file.cleanup().await;
        result
    }
}

enum BoundedRead {
    WithinLimit(Vec<u8>),
    ExceededLimit,
}

/// Reads at most `limit` bytes; if the stream produces more than `limit` bytes,
/// drains the remainder without storing it and reports `ExceededLimit`.
async fn read_bounded_strict<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> std::io::Result<BoundedRead> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut exceeded = false;

    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        if !exceeded {
            if buf.len().saturating_add(n) > limit {
                exceeded = true;
                buf.clear();
                buf.shrink_to_fit();
            } else {
                buf.extend_from_slice(&chunk[..n]);
            }
        }
    }

    if exceeded {
        Ok(BoundedRead::ExceededLimit)
    } else {
        Ok(BoundedRead::WithinLimit(buf))
    }
}

/// Retains up to `limit` bytes for diagnostics while draining any excess so the child never blocks on a full pipe.
async fn read_bounded_drain<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];

    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let remaining = limit.saturating_sub(buf.len());
        if remaining > 0 {
            buf.extend_from_slice(&chunk[..n.min(remaining)]);
        }
    }

    Ok(buf)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThumbnailMediaKind {
    Video,
    Image,
}

fn classify_media_mime(mime_type: &str) -> Option<ThumbnailMediaKind> {
    let base = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    match base.as_str() {
        "video/mp4" | "video/quicktime" | "video/webm" | "video/x-m4v" | "video/3gpp"
        | "video/mpeg" | "video/ogg" => Some(ThumbnailMediaKind::Video),
        "image/jpeg" | "image/jpg" | "image/png" | "image/webp" | "image/gif" => {
            Some(ThumbnailMediaKind::Image)
        }
        _ => None,
    }
}

fn safe_extension_for_mime(mime_type: &str, kind: ThumbnailMediaKind) -> &'static str {
    let base = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    match base.as_str() {
        "video/mp4" | "video/x-m4v" => ".mp4",
        "video/quicktime" => ".mov",
        "video/webm" => ".webm",
        "video/3gpp" => ".3gp",
        "video/mpeg" => ".mpeg",
        "video/ogg" => ".ogv",
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/png" => ".png",
        "image/webp" => ".webp",
        "image/gif" => ".gif",
        _ => match kind {
            ThumbnailMediaKind::Video => ".mp4",
            ThumbnailMediaKind::Image => ".img",
        },
    }
}

/// Builds deduplicated seek timestamps in priority order:
/// sanitized hint (if provided) -> 1.0s fallback -> 0.0s final fallback.
pub fn build_seek_candidates(hint_seconds: Option<f64>) -> Vec<f64> {
    let mut candidates = Vec::with_capacity(3);
    if let Some(hint) = sanitize_cover_timestamp_seconds(hint_seconds) {
        candidates.push(hint);
    }
    for fallback in FALLBACK_SEEK_SECONDS {
        if !candidates
            .iter()
            .any(|existing| (existing - fallback).abs() < SEEK_DEDUP_EPSILON)
        {
            candidates.push(fallback);
        }
    }
    candidates
}

fn is_jpeg_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 3 && bytes[0..3] == [0xFF, 0xD8, 0xFF]
}

fn encode_jpeg_data_url(jpeg_bytes: &[u8]) -> String {
    format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(jpeg_bytes)
    )
}

fn truncate_log(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

/// RAII temporary file guard that deletes the file asynchronously on normal exit
/// and synchronously on drop (covering errors, timeouts, task cancellation, and panics).
struct TempMediaFile {
    path: PathBuf,
    cleaned: bool,
}

impl TempMediaFile {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            cleaned: false,
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    async fn cleanup(mut self) {
        let _ = tokio::fs::remove_file(&self.path).await;
        self.cleaned = true;
    }
}

impl Drop for TempMediaFile {
    fn drop(&mut self) {
        if !self.cleaned {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Fetches an Instagram post's cover photo (`EmbeddedMediaImage` poster or `og:image`) into memory
/// with SSRF protection. Implementations are best-effort; pipeline callers must treat `Ok(None)`
/// and errors as non-fatal.
#[async_trait]
pub trait OgImageFetcher: Send + Sync {
    fn is_enabled(&self) -> bool {
        true
    }

    async fn fetch_og_image(&self, source_url: &str) -> Result<Option<TemporaryMedia>, AiError>;

    /// Downloads a pre-extracted, Meta-CDN-validated embed poster image URL without re-fetching
    /// the Instagram embed HTML.
    async fn fetch_embed_poster_image(
        &self,
        _poster_url: &str,
    ) -> Result<Option<TemporaryMedia>, AiError> {
        Ok(None)
    }
}

/// No-op `og:image` fetcher used when `AUTO_COVER_THUMBNAIL=false` or in unit tests without network fetches.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopOgImageFetcher;

#[async_trait]
impl OgImageFetcher for NoopOgImageFetcher {
    fn is_enabled(&self) -> bool {
        false
    }

    async fn fetch_og_image(&self, _source_url: &str) -> Result<Option<TemporaryMedia>, AiError> {
        Ok(None)
    }
}

/// SSRF-hardened cover image fetcher for public Instagram permalinks.
/// Restricts HTML fetches strictly to Instagram HTTPS permalinks with `facebookexternalhit/1.1`
/// and downloads extracted poster or `og:image` URLs via DNS-pinned HTTPS fetches.
#[derive(Debug, Clone)]
pub struct HttpOgImageFetcher {
    max_html_bytes: usize,
    max_image_bytes: usize,
    timeout: Duration,
}

impl HttpOgImageFetcher {
    pub fn new(media_max_bytes: usize) -> Self {
        Self {
            max_html_bytes: OG_HTML_MAX_BYTES,
            max_image_bytes: media_max_bytes.clamp(1, OG_IMAGE_MAX_BYTES),
            timeout: OG_FETCH_TIMEOUT,
        }
    }
}

#[async_trait]
impl OgImageFetcher for HttpOgImageFetcher {
    async fn fetch_og_image(&self, source_url: &str) -> Result<Option<TemporaryMedia>, AiError> {
        if !is_instagram_https_permalink(source_url) {
            return Ok(None);
        }

        let total_deadline = Instant::now() + self.timeout;
        let remaining_or_timeout = || -> Result<Duration, AiError> {
            total_deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .ok_or_else(|| AiError::MediaFetch("og:image fetch timed out".to_string()))
        };

        let html_payload = fetch_https_pinned(
            source_url,
            self.max_html_bytes,
            remaining_or_timeout()?,
            OG_CONNECT_TIMEOUT,
            Some(OG_USER_AGENT),
            |hop_url| {
                if is_allowed_instagram_html_url(hop_url) {
                    Ok(())
                } else {
                    Err(AiError::SsrfBlocked(format!(
                        "disallowed Instagram HTML redirect target: {}",
                        hop_url.host_str().unwrap_or("<missing>")
                    )))
                }
            },
        )
        .await?;

        let final_path = html_payload.final_url.path().to_ascii_lowercase();
        if final_path == "/accounts/login" || final_path.starts_with("/accounts/login/") {
            debug!("Instagram permalink redirected to login page; skipping og:image extraction");
            return Ok(None);
        }

        if let Some(ref ct) = html_payload.content_type {
            let lower_ct = ct.to_ascii_lowercase();
            if lower_ct != "text/html" && lower_ct != "application/xhtml+xml" {
                debug!(
                    content_type = %ct,
                    "ignoring non-HTML response while fetching Instagram og:image"
                );
                return Ok(None);
            }
        }

        let html = String::from_utf8_lossy(&html_payload.bytes);
        let Some(og_image_url) = extract_og_image_url(&html) else {
            return Ok(None);
        };

        let img_payload = fetch_https_pinned(
            &og_image_url,
            self.max_image_bytes,
            remaining_or_timeout()?,
            OG_CONNECT_TIMEOUT,
            None,
            |hop_url| {
                if is_allowed_og_image_url(hop_url.as_str()) {
                    Ok(())
                } else {
                    Err(AiError::SsrfBlocked(format!(
                        "disallowed og:image redirect target: {}",
                        hop_url.host_str().unwrap_or("<missing>")
                    )))
                }
            },
        )
        .await?;

        let Some(mime_type) = detect_image_mime(&img_payload.bytes) else {
            warn!(
                byte_len = img_payload.bytes.len(),
                content_type = img_payload.content_type.as_deref().unwrap_or(""),
                "discarding og:image response with unrecognized image magic bytes"
            );
            return Ok(None);
        };

        Ok(Some(TemporaryMedia {
            bytes: img_payload.bytes,
            mime_type: mime_type.to_string(),
        }))
    }

    async fn fetch_embed_poster_image(
        &self,
        poster_url: &str,
    ) -> Result<Option<TemporaryMedia>, AiError> {
        let Some(validated_url) = parse_allowed_embed_poster_url(poster_url) else {
            return Err(AiError::SsrfBlocked(
                "disallowed Instagram embed poster image URL".to_string(),
            ));
        };

        let img_payload = fetch_https_pinned(
            &validated_url,
            self.max_image_bytes,
            self.timeout,
            OG_CONNECT_TIMEOUT,
            None,
            |hop_url| {
                if is_allowed_embed_poster_url(hop_url.as_str()) {
                    Ok(())
                } else {
                    Err(AiError::SsrfBlocked(format!(
                        "disallowed Instagram embed poster redirect target: {}",
                        hop_url.host_str().unwrap_or("<missing>")
                    )))
                }
            },
        )
        .await?;

        let Some(mime_type) = detect_image_mime(&img_payload.bytes) else {
            warn!(
                byte_len = img_payload.bytes.len(),
                content_type = img_payload.content_type.as_deref().unwrap_or(""),
                "discarding embed poster response with unrecognized image magic bytes"
            );
            return Ok(None);
        };

        Ok(Some(TemporaryMedia {
            bytes: img_payload.bytes,
            mime_type: mime_type.to_string(),
        }))
    }
}

/// Validates that an extracted `og:image` URL is a safe public `https://` image URL
/// (port 443, either on a Meta/Instagram media CDN host or ending with a supported image extension,
/// and never targeting local/internal hostnames or private/non-public IP literals).
pub fn is_allowed_og_image_url(raw_url: &str) -> bool {
    parse_allowed_og_image_url(raw_url).is_some()
}

fn parse_allowed_og_image_url(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }

    let parsed = Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port_or_known_default() != Some(443)
    {
        return None;
    }

    let is_meta_cdn = match parsed.host()? {
        Host::Ipv4(v4) => {
            if is_blocked_ip(IpAddr::V4(v4)) {
                return None;
            }
            false
        }
        Host::Ipv6(v6) => {
            if is_blocked_ip(IpAddr::V6(v6)) {
                return None;
            }
            false
        }
        Host::Domain(domain) => {
            if is_blocked_hostname(domain) {
                return None;
            }
            is_meta_media_cdn_host(domain)
        }
    };

    if is_meta_cdn {
        return Some(parsed.to_string());
    }

    let path = parsed.path().to_ascii_lowercase();
    if [".jpg", ".jpeg", ".png", ".webp"]
        .iter()
        .any(|ext| path.ends_with(ext))
    {
        return Some(parsed.to_string());
    }

    None
}

/// Decodes common named and numeric HTML character references in a single pass.
pub fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }

    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        let after_amp = &rest[amp_idx..];

        let mut decoded = None;
        let max_scan = after_amp.len().min(16);
        if let Some(semi_idx) = after_amp.as_bytes()[..max_scan]
            .iter()
            .position(|&b| b == b';')
        {
            let entity = &after_amp[1..semi_idx];
            if !entity.is_empty()
                && !entity.contains('&')
                && !entity.chars().any(char::is_whitespace)
            {
                decoded = decode_single_entity(entity).map(|ch| (ch, semi_idx + 1));
            }
        }

        if let Some((ch, consumed)) = decoded {
            out.push(ch);
            rest = &after_amp[consumed..];
        } else {
            out.push('&');
            rest = &after_amp[1..];
        }
    }

    out.push_str(rest);
    out
}

fn decode_single_entity(entity: &str) -> Option<char> {
    if entity.eq_ignore_ascii_case("amp") {
        return Some('&');
    }
    if entity.eq_ignore_ascii_case("quot") {
        return Some('"');
    }
    if entity.eq_ignore_ascii_case("apos") {
        return Some('\'');
    }
    if entity.eq_ignore_ascii_case("lt") {
        return Some('<');
    }
    if entity.eq_ignore_ascii_case("gt") {
        return Some('>');
    }
    if entity.eq_ignore_ascii_case("nbsp") {
        return Some('\u{00A0}');
    }

    if let Some(hex_digits) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        if hex_digits.is_empty() || hex_digits.len() > 6 {
            return None;
        }
        let code = u32::from_str_radix(hex_digits, 16).ok()?;
        return filter_safe_decoded_char(code);
    }

    if let Some(dec_digits) = entity.strip_prefix('#') {
        if dec_digits.is_empty() || dec_digits.len() > 7 {
            return None;
        }
        let code = dec_digits.parse::<u32>().ok()?;
        return filter_safe_decoded_char(code);
    }

    None
}

fn filter_safe_decoded_char(code: u32) -> Option<char> {
    if code == 0 {
        return None;
    }
    char::from_u32(code).filter(|c| !c.is_control())
}

/// Extracts and validates the best `og:image` (or fallback `twitter:image`) HTTPS URL from HTML.
/// Operates in linear time without regex backtracking and skips HTML comments, `<script>`, and `<style>`.
pub fn extract_og_image_url(html: &str) -> Option<String> {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut fallback: Option<String> = None;

    while i < len {
        let Some(rel_lt) = bytes[i..].iter().position(|&b| b == b'<') else {
            break;
        };
        i += rel_lt;

        if bytes[i..].starts_with(b"<!--") {
            match find_ascii_subslice(&bytes[i + 4..], b"-->") {
                Some(rel_end) => {
                    i = i + 4 + rel_end + 3;
                    continue;
                }
                None => break,
            }
        }

        if starts_with_tag_name(&bytes[i..], b"script") {
            i = skip_raw_text_element(bytes, i + 7, b"script");
            continue;
        }

        if starts_with_tag_name(&bytes[i..], b"style") {
            i = skip_raw_text_element(bytes, i + 6, b"style");
            continue;
        }

        if starts_with_tag_name(&bytes[i..], b"meta") {
            let attr_start = i + 5;
            let Some(tag_end) = find_tag_end(bytes, attr_start) else {
                break;
            };

            let attr_str = &html[attr_start..tag_end];
            if let Some((priority, content)) = parse_meta_image_candidate(attr_str) {
                let decoded = decode_html_entities(content.trim());
                if let Some(valid_url) = parse_allowed_og_image_url(&decoded) {
                    match priority {
                        MetaImagePriority::Primary => return Some(valid_url),
                        MetaImagePriority::Fallback => {
                            if fallback.is_none() {
                                fallback = Some(valid_url);
                            }
                        }
                    }
                }
            }

            i = tag_end + 1;
            continue;
        }

        i += 1;
    }

    fallback
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetaImagePriority {
    Primary,
    Fallback,
}

fn starts_with_tag_name(slice: &[u8], name: &[u8]) -> bool {
    if slice.len() <= name.len() || slice[0] != b'<' {
        return false;
    }
    if !slice[1..1 + name.len()].eq_ignore_ascii_case(name) {
        return false;
    }
    matches!(
        slice.get(1 + name.len()),
        Some(b) if b.is_ascii_whitespace() || *b == b'/' || *b == b'>'
    )
}

fn skip_raw_text_element(bytes: &[u8], from: usize, tag_name: &[u8]) -> usize {
    let Some(open_end) = find_tag_end(bytes, from) else {
        return bytes.len();
    };
    let mut pos = open_end + 1;
    while pos < bytes.len() {
        let Some(rel_lt) = bytes[pos..].iter().position(|&b| b == b'<') else {
            return bytes.len();
        };
        pos += rel_lt;
        if pos + 2 + tag_name.len() <= bytes.len()
            && bytes[pos + 1] == b'/'
            && bytes[pos + 2..pos + 2 + tag_name.len()].eq_ignore_ascii_case(tag_name)
        {
            let after_name = pos + 2 + tag_name.len();
            if matches!(
                bytes.get(after_name),
                Some(b) if b.is_ascii_whitespace() || *b == b'>'
            ) {
                if let Some(close_gt) = bytes[after_name..].iter().position(|&b| b == b'>') {
                    return after_name + close_gt + 1;
                }
                return bytes.len();
            }
        }
        pos += 1;
    }
    bytes.len()
}

fn find_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => return Some(i),
                _ => {}
            },
        }
        i += 1;
    }
    None
}

fn find_ascii_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn for_each_html_attr<'a, F>(attrs: &'a str, mut on_attr: F)
where
    F: FnMut(&'a str, &'a str),
{
    let bytes = attrs.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }

        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
            && bytes[i] != b'>'
        {
            i += 1;
        }
        let attr_name = &attrs[name_start..i];
        if attr_name.is_empty() {
            i += 1;
            continue;
        }

        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        let attr_val = if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= len {
                ""
            } else if bytes[i] == b'"' || bytes[i] == b'\'' {
                let quote = bytes[i];
                i += 1;
                let val_start = i;
                while i < len && bytes[i] != quote {
                    i += 1;
                }
                let val = &attrs[val_start..i];
                if i < len {
                    i += 1;
                }
                val
            } else {
                let val_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                let raw = &attrs[val_start..i];
                if i == len {
                    raw.trim_end_matches('/')
                } else {
                    raw
                }
            }
        } else {
            ""
        };

        on_attr(attr_name, attr_val);
    }
}

fn parse_meta_image_candidate(attrs: &str) -> Option<(MetaImagePriority, &str)> {
    let mut property_val: Option<&str> = None;
    let mut name_val: Option<&str> = None;
    let mut content_val: Option<&str> = None;

    for_each_html_attr(attrs, |attr_name, attr_val| {
        if attr_name.eq_ignore_ascii_case("property") && property_val.is_none() {
            property_val = Some(attr_val);
        } else if attr_name.eq_ignore_ascii_case("name") && name_val.is_none() {
            name_val = Some(attr_val);
        } else if attr_name.eq_ignore_ascii_case("content") && content_val.is_none() {
            content_val = Some(attr_val);
        }
    });

    let content = content_val.filter(|c| !c.trim().is_empty())?;
    let key_priority = |key: &str| -> Option<MetaImagePriority> {
        let lower = key.trim().to_ascii_lowercase();
        match lower.as_str() {
            "og:image" | "og:image:secure_url" => Some(MetaImagePriority::Primary),
            "twitter:image" | "twitter:image:src" => Some(MetaImagePriority::Fallback),
            _ => None,
        }
    };

    let priority = property_val
        .and_then(key_priority)
        .or_else(|| name_val.and_then(key_priority))?;

    Some((priority, content))
}

fn parse_embed_media_img_src(attrs: &str) -> Option<&str> {
    let mut has_embed_class = false;
    let mut src_val: Option<&str> = None;

    for_each_html_attr(attrs, |attr_name, attr_val| {
        if attr_name.eq_ignore_ascii_case("class") {
            if attr_val
                .split_ascii_whitespace()
                .any(|token| token == "EmbeddedMediaImage")
            {
                has_embed_class = true;
            }
        } else if attr_name.eq_ignore_ascii_case("src") && src_val.is_none() {
            src_val = Some(attr_val);
        }
    });

    if !has_embed_class {
        return None;
    }
    src_val.filter(|s| !s.trim().is_empty())
}

fn extract_embed_media_img_url(html: &str) -> Option<String> {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        let Some(rel_lt) = bytes[i..].iter().position(|&b| b == b'<') else {
            break;
        };
        i += rel_lt;

        if bytes[i..].starts_with(b"<!--") {
            match find_ascii_subslice(&bytes[i + 4..], b"-->") {
                Some(rel_end) => {
                    i = i + 4 + rel_end + 3;
                    continue;
                }
                None => break,
            }
        }

        if starts_with_tag_name(&bytes[i..], b"script") {
            i = skip_raw_text_element(bytes, i + 7, b"script");
            continue;
        }

        if starts_with_tag_name(&bytes[i..], b"style") {
            i = skip_raw_text_element(bytes, i + 6, b"style");
            continue;
        }

        if starts_with_tag_name(&bytes[i..], b"img") {
            let attr_start = i + 4;
            let Some(tag_end) = find_tag_end(bytes, attr_start) else {
                break;
            };

            let attr_str = &html[attr_start..tag_end];
            if let Some(raw_src) = parse_embed_media_img_src(attr_str) {
                let decoded = decode_html_entities(raw_src.trim());
                if let Some(valid_url) = parse_allowed_embed_poster_url(&decoded) {
                    return Some(valid_url);
                }
            }

            i = tag_end + 1;
            continue;
        }

        if bytes.get(i + 1).is_some_and(u8::is_ascii_alphabetic) {
            let Some(tag_end) = find_tag_end(bytes, i + 1) else {
                break;
            };
            i = tag_end + 1;
            continue;
        }

        i += 1;
    }

    None
}

fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if is_jpeg_bytes(bytes) {
        Some("image/jpeg")
    } else if bytes.len() >= 8 && bytes[0..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A] {
        Some("image/png")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

/// Safely encodes raw JPEG/PNG/WebP bytes directly as a `data:` URL if within `MAX_COVER_IMAGE_LEN`
/// and passing `validate_cover_image`. Used as a fallback when `ffmpeg` conversion returns `None`.
pub fn encode_safe_image_data_url(bytes: &[u8]) -> Option<String> {
    let prefix = match detect_image_mime(bytes)? {
        "image/jpeg" => "data:image/jpeg;base64",
        "image/png" => "data:image/png;base64",
        "image/webp" => "data:image/webp;base64",
        _ => return None,
    };

    let encoded_len = bytes.len().div_ceil(3).saturating_mul(4);
    if prefix.len().saturating_add(1).saturating_add(encoded_len) > MAX_COVER_IMAGE_LEN {
        return None;
    }

    let candidate = format!("{prefix},{}", BASE64_STANDARD.encode(bytes));
    validate_cover_image(&candidate).ok()
}

/// Media URLs extracted from a single Instagram `/embed/captioned/` HTML response.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ResolvedEmbedMedia {
    pub video_url: Option<String>,
    pub poster_url: Option<String>,
}

/// Resolves direct MP4 video and play-button-free poster image URLs from a public Instagram embed
/// page with SSRF protection. Implementations are best-effort; callers must treat `Ok(None)` /
/// empty results and errors as non-fatal.
#[async_trait]
pub trait EmbedVideoResolver: Send + Sync {
    fn is_enabled(&self) -> bool {
        true
    }

    async fn resolve_video_url(&self, source_url: &str) -> Result<Option<String>, AiError>;

    /// Resolves both `video_url` and play-button-free `poster_url` from a single embed HTML fetch.
    async fn resolve_embed_media(&self, source_url: &str) -> Result<ResolvedEmbedMedia, AiError> {
        Ok(ResolvedEmbedMedia {
            video_url: self.resolve_video_url(source_url).await?,
            poster_url: None,
        })
    }
}

/// No-op embed video resolver used in unit tests without network fetches or when disabled.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopEmbedVideoResolver;

#[async_trait]
impl EmbedVideoResolver for NoopEmbedVideoResolver {
    fn is_enabled(&self) -> bool {
        false
    }

    async fn resolve_video_url(&self, _source_url: &str) -> Result<Option<String>, AiError> {
        Ok(None)
    }
}

/// SSRF-hardened Instagram embed media resolver.
/// Fetches `https://www.instagram.com/<kind>/<shortcode>/embed/captioned/` via DNS-pinned HTTPS
/// with `facebookexternalhit/1.1` and strict host/redirect/size/timeout guards, extracting
/// validated Meta CDN `video_url` and play-button-free `poster_url` in a single request.
#[derive(Debug, Clone)]
pub struct HttpEmbedVideoResolver {
    max_html_bytes: usize,
    timeout: Duration,
}

impl Default for HttpEmbedVideoResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpEmbedVideoResolver {
    pub fn new() -> Self {
        Self {
            max_html_bytes: EMBED_HTML_MAX_BYTES,
            timeout: EMBED_FETCH_TIMEOUT,
        }
    }
}

const LOGIN_REDIRECT_MARKER: &str = "redirected to Instagram login page";

#[async_trait]
impl EmbedVideoResolver for HttpEmbedVideoResolver {
    async fn resolve_video_url(&self, source_url: &str) -> Result<Option<String>, AiError> {
        Ok(self.resolve_embed_media(source_url).await?.video_url)
    }

    async fn resolve_embed_media(&self, source_url: &str) -> Result<ResolvedEmbedMedia, AiError> {
        let Some(embed_url) = build_instagram_embed_url(source_url) else {
            return Ok(ResolvedEmbedMedia::default());
        };
        let embed_host = Url::parse(&embed_url)
            .ok()
            .and_then(|u| u.host_str().map(ToOwned::to_owned))
            .unwrap_or_default();

        let html_payload = match fetch_https_pinned(
            &embed_url,
            self.max_html_bytes,
            self.timeout,
            EMBED_CONNECT_TIMEOUT,
            Some(EMBED_USER_AGENT),
            |hop_url| {
                if !is_allowed_instagram_html_url(hop_url) {
                    return Err(AiError::SsrfBlocked(format!(
                        "disallowed Instagram embed redirect target: {}",
                        hop_url.host_str().unwrap_or("<missing>")
                    )));
                }
                let hop_path = hop_url.path().to_ascii_lowercase();
                if hop_path == "/accounts/login" || hop_path.starts_with("/accounts/login/") {
                    warn!(
                        embed_host = %embed_host,
                        redirect_host = hop_url.host_str().unwrap_or("<missing>"),
                        redirect_path = %hop_path,
                        "Instagram embed redirected to login page; aborting fetch early"
                    );
                    return Err(AiError::MediaFetch(LOGIN_REDIRECT_MARKER.to_string()));
                }
                Ok(())
            },
        )
        .await
        {
            Ok(payload) => payload,
            Err(AiError::MediaFetch(msg)) if msg == LOGIN_REDIRECT_MARKER => {
                return Ok(ResolvedEmbedMedia::default());
            }
            Err(err) => {
                warn!(
                    embed_host = %embed_host,
                    error = %err,
                    "Instagram embed HTML fetch failed"
                );
                return Err(err);
            }
        };

        let final_host = html_payload.final_url.host_str().unwrap_or("<missing>");
        let final_path = html_payload.final_url.path().to_ascii_lowercase();
        if final_path == "/accounts/login" || final_path.starts_with("/accounts/login/") {
            warn!(
                final_host = %final_host,
                final_path = %final_path,
                status = html_payload.status,
                "Instagram embed landed on login page; skipping media extraction"
            );
            return Ok(ResolvedEmbedMedia::default());
        }

        if let Some(ref ct) = html_payload.content_type {
            let lower_ct = ct.to_ascii_lowercase();
            if lower_ct != "text/html" && lower_ct != "application/xhtml+xml" {
                warn!(
                    final_host = %final_host,
                    status = html_payload.status,
                    content_type = %ct,
                    "ignoring non-HTML response while fetching Instagram embed page"
                );
                return Ok(ResolvedEmbedMedia::default());
            }
        }

        let html = String::from_utf8_lossy(&html_payload.bytes);
        let video_url = extract_embed_video_url(&html);
        let poster_url = extract_embed_poster_url(&html);
        let has_video_url = video_url.is_some();
        let has_poster_url = poster_url.is_some();

        if has_video_url || has_poster_url {
            info!(
                final_host = %final_host,
                status = html_payload.status,
                html_bytes = html_payload.bytes.len(),
                has_video_url,
                has_poster_url,
                "resolved Instagram embed media metadata"
            );
        } else {
            warn!(
                final_host = %final_host,
                status = html_payload.status,
                html_bytes = html_payload.bytes.len(),
                has_video_url,
                has_poster_url,
                "Instagram embed HTML contained neither video_url nor poster_url"
            );
        }

        Ok(ResolvedEmbedMedia {
            video_url,
            poster_url,
        })
    }
}

/// Validates that an extracted Instagram embed `video_url` is a safe `https://` port-443 URL
/// without credentials hosted on a Meta/Instagram media CDN domain.
pub fn is_allowed_embed_video_url(raw_url: &str) -> bool {
    parse_allowed_embed_video_url(raw_url).is_some()
}

pub(crate) fn parse_allowed_embed_video_url(raw_url: &str) -> Option<String> {
    parse_allowed_meta_cdn_url(raw_url)
}

/// Validates that an extracted Instagram embed poster URL (`EmbeddedMediaImage` / `display_url`)
/// is a safe `https://` port-443 URL without credentials hosted on a Meta/Instagram media CDN domain.
pub fn is_allowed_embed_poster_url(raw_url: &str) -> bool {
    parse_allowed_embed_poster_url(raw_url).is_some()
}

pub(crate) fn parse_allowed_embed_poster_url(raw_url: &str) -> Option<String> {
    parse_allowed_meta_cdn_url(raw_url)
}

fn parse_allowed_meta_cdn_url(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }

    let parsed = Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port_or_known_default() != Some(443)
    {
        return None;
    }

    match parsed.host()? {
        Host::Domain(domain) => {
            if is_blocked_hostname(domain) || !is_meta_media_cdn_host(domain) {
                return None;
            }
            Some(parsed.to_string())
        }
        Host::Ipv4(_) | Host::Ipv6(_) => None,
    }
}

/// Extracts and validates the first safe Meta CDN `video_url` from Instagram embed HTML.
/// Supports both JS-escaped JSON (`\"video_url\":\"...\"`) and standard JSON (`"video_url":"..."`)
/// in a single UTF-8-safe, linear-time, panic-free scan.
pub fn extract_embed_video_url(html: &str) -> Option<String> {
    extract_embed_json_url(html, b"video_url")
}

/// Extracts and validates a play-button-free poster image URL from Instagram `/embed/captioned/` HTML.
/// Priority:
/// 1. `<img ... class="...EmbeddedMediaImage..." ... src="...">` (attribute order independent, HTML entity decoded)
/// 2. JS-escaped or standard JSON `display_url`
///
/// All candidates must pass strict Meta media CDN HTTPS port-443 validation.
pub fn extract_embed_poster_url(html: &str) -> Option<String> {
    extract_embed_media_img_url(html).or_else(|| extract_embed_json_url(html, b"display_url"))
}

fn extract_embed_json_url(html: &str, key: &[u8]) -> Option<String> {
    let bytes = html.as_bytes();
    let mut cursor = 0;

    while let Some(rel) = find_ascii_subslice(&bytes[cursor..], key) {
        let key_pos = cursor + rel;
        let after_key = key_pos + key.len();

        let (raw_candidate, escaped, next_cursor) = if key_pos >= 2
            && &bytes[key_pos - 2..key_pos] == b"\\\""
            && bytes[after_key..].starts_with(b"\\\"")
        {
            let (cand, next) = extract_embed_video_value(html, after_key + 2, true);
            (cand, true, next)
        } else if key_pos >= 1
            && bytes[key_pos - 1] == b'"'
            && !(key_pos >= 2 && bytes[key_pos - 2] == b'\\')
            && bytes.get(after_key) == Some(&b'"')
        {
            let (cand, next) = extract_embed_video_value(html, after_key + 1, false);
            (cand, false, next)
        } else {
            (None, false, after_key)
        };

        if let Some(raw_val) = raw_candidate {
            if let Some(unescaped) = unescape_embed_video_url(raw_val, escaped) {
                if let Some(valid_url) = parse_allowed_meta_cdn_url(&unescaped) {
                    return Some(valid_url);
                }
            }
        }

        cursor = next_cursor.max(after_key);
    }

    None
}

fn extract_embed_video_value(html: &str, mut pos: usize, escaped: bool) -> (Option<&str>, usize) {
    let bytes = html.as_bytes();
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    if bytes.get(pos) != Some(&b':') {
        return (None, pos);
    }
    pos += 1;
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }

    if escaped {
        if !bytes[pos..].starts_with(b"\\\"") {
            return (None, pos);
        }
        pos += 2;
        let start = pos;
        let max_end = bytes
            .len()
            .min(start.saturating_add(MAX_EMBED_VIDEO_URL_RAW_LEN));

        while pos < max_end {
            match bytes[pos] {
                b'"' => return (None, pos + 1),
                b'\\' => {
                    if pos + 1 >= bytes.len() {
                        return (None, bytes.len());
                    }
                    if bytes[pos + 1] == b'"' {
                        return (Some(&html[start..pos]), pos + 2);
                    }
                    let next_len = html[pos + 1..].chars().next().map_or(0, char::len_utf8);
                    pos += 1 + next_len;
                }
                _ => {
                    let ch_len = html[pos..].chars().next().map_or(1, char::len_utf8);
                    pos += ch_len;
                }
            }
        }
        (None, pos)
    } else {
        if bytes.get(pos) != Some(&b'"') {
            return (None, pos);
        }
        pos += 1;
        let start = pos;
        let max_end = bytes
            .len()
            .min(start.saturating_add(MAX_EMBED_VIDEO_URL_RAW_LEN));

        while pos < max_end {
            match bytes[pos] {
                b'"' => return (Some(&html[start..pos]), pos + 1),
                b'\\' => {
                    if pos + 1 >= bytes.len() {
                        return (None, bytes.len());
                    }
                    let next_len = html[pos + 1..].chars().next().map_or(0, char::len_utf8);
                    pos += 1 + next_len;
                }
                _ => {
                    let ch_len = html[pos..].chars().next().map_or(1, char::len_utf8);
                    pos += ch_len;
                }
            }
        }
        (None, pos)
    }
}

fn unescape_embed_video_url(raw: &str, escaped_json: bool) -> Option<String> {
    let pass1 = unescape_json_string(raw)?;
    if escaped_json && pass1.contains('\\') {
        unescape_json_string(&pass1)
    } else {
        Some(pass1)
    }
}

fn unescape_json_string(raw: &str) -> Option<String> {
    if !raw.contains('\\') {
        return Some(raw.to_string());
    }

    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();

    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }

        match chars.next()? {
            '/' => out.push('/'),
            '\\' => out.push('\\'),
            '"' => out.push('"'),
            '\'' => out.push('\''),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'b' => out.push('\u{0008}'),
            'f' => out.push('\u{000C}'),
            'u' => {
                let code = parse_hex_u16(&mut chars)?;
                if (0xD800..=0xDBFF).contains(&code) {
                    if chars.next()? != '\\' || chars.next()? != 'u' {
                        return None;
                    }
                    let low = parse_hex_u16(&mut chars)?;
                    if !(0xDC00..=0xDFFF).contains(&low) {
                        return None;
                    }
                    let combined =
                        0x10000 + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                    out.push(filter_safe_decoded_char(combined)?);
                } else if (0xDC00..=0xDFFF).contains(&code) {
                    return None;
                } else {
                    out.push(filter_safe_decoded_char(code as u32)?);
                }
            }
            _ => return None,
        }
    }

    Some(out)
}

fn parse_hex_u16(chars: &mut std::str::Chars<'_>) -> Option<u16> {
    let mut val: u16 = 0;
    for _ in 0..4 {
        let digit = chars.next()?.to_digit(16)?;
        val = (val << 4) | (digit as u16);
    }
    Some(val)
}
