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
use tracing::{debug, warn};
use uuid::Uuid;

use crate::domain::{validate_cover_image, MAX_COVER_IMAGE_LEN};
use crate::gemini::{sanitize_cover_timestamp_seconds, TemporaryMedia};

const DEFAULT_FFMPEG_BIN: &str = "ffmpeg";
const DEFAULT_FFMPEG_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_MAX_CONCURRENT_EXTRACTIONS: usize = 1;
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
