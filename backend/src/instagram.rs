use async_trait::async_trait;
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;
use thiserror::Error;
use tracing::debug;
use url::Url;

type HmacSha256 = Hmac<Sha256>;

const VERIFY_TOKEN_DOMAIN: &[u8] = b"magician-instagram-verify-token-v1";

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SignatureError {
    #[error("app secret is not configured")]
    EmptySecret,
    #[error("missing X-Hub-Signature-256 header")]
    MissingHeader,
    #[error("malformed X-Hub-Signature-256 header")]
    InvalidFormat,
    #[error("signature verification failed")]
    Mismatch,
}

#[derive(Debug, Error)]
pub enum WebhookError {
    #[error("invalid webhook JSON payload: {0}")]
    InvalidJson(#[from] serde_json::Error),
}

/// Verifies Meta's `X-Hub-Signature-256` header (`sha256=<64-hex>`) in constant time.
pub fn verify_signature(
    app_secret: &str,
    raw_body: &[u8],
    header_value: Option<&str>,
) -> Result<(), SignatureError> {
    if app_secret.is_empty() {
        return Err(SignatureError::EmptySecret);
    }

    let header = header_value
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .ok_or(SignatureError::MissingHeader)?;

    let hex_sig = header
        .strip_prefix("sha256=")
        .ok_or(SignatureError::InvalidFormat)?;

    if hex_sig.len() != 64 {
        return Err(SignatureError::InvalidFormat);
    }

    let expected_bytes = hex::decode(hex_sig).map_err(|_| SignatureError::InvalidFormat)?;
    if expected_bytes.len() != 32 {
        return Err(SignatureError::InvalidFormat);
    }

    let mut mac = HmacSha256::new_from_slice(app_secret.as_bytes())
        .map_err(|_| SignatureError::EmptySecret)?;
    mac.update(raw_body);
    mac.verify_slice(&expected_bytes)
        .map_err(|_| SignatureError::Mismatch)
}

/// Constant-time verification token check using keyed HMAC digests to avoid length/timing leaks.
pub fn verify_webhook_token(expected: &str, provided: &str) -> bool {
    if expected.is_empty() {
        return false;
    }

    let Ok(mut expected_mac) = HmacSha256::new_from_slice(VERIFY_TOKEN_DOMAIN) else {
        return false;
    };
    expected_mac.update(expected.as_bytes());
    let expected_tag = expected_mac.finalize().into_bytes();

    let Ok(mut provided_mac) = HmacSha256::new_from_slice(VERIFY_TOKEN_DOMAIN) else {
        return false;
    };
    provided_mac.update(provided.as_bytes());

    provided_mac.verify_slice(&expected_tag).is_ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstagramMessageEvent {
    pub sender_id: String,
    pub mid: Option<String>,
    pub source_content_id: Option<String>,
    pub caption: Option<String>,
    pub source_url: Option<String>,
    pub media_url: Option<String>,
    pub media_kind: MediaKind,
    pub source_author: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedInstagramEvent {
    Message(InstagramMessageEvent),
    Unsupported {
        sender_id: String,
        mid: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
struct WebhookPayload {
    #[serde(default)]
    entry: Vec<WebhookEntry>,
}

#[derive(Debug, Deserialize)]
struct WebhookEntry {
    #[serde(default)]
    messaging: Vec<MessagingItem>,
}

#[derive(Debug, Deserialize)]
struct MessagingItem {
    sender: Option<WebhookActor>,
    message: Option<WebhookMessage>,
}

#[derive(Debug, Deserialize)]
struct WebhookActor {
    id: String,
}

#[derive(Debug, Deserialize)]
struct WebhookMessage {
    mid: Option<String>,
    text: Option<String>,
    #[serde(default)]
    is_echo: bool,
    #[serde(default)]
    is_unsupported: bool,
    #[serde(default)]
    attachments: Vec<WebhookAttachment>,
}

#[derive(Debug, Deserialize)]
struct WebhookAttachment {
    #[serde(rename = "type")]
    attachment_type: Option<String>,
    payload: Option<AttachmentPayload>,
}

#[derive(Debug, Default, Deserialize)]
struct AttachmentPayload {
    url: Option<String>,
    permalink: Option<String>,
    media_url: Option<String>,
    title: Option<String>,
    caption: Option<String>,
    reel_video_id: Option<serde_json::Value>,
    ig_post_media_id: Option<serde_json::Value>,
    author: Option<String>,
    username: Option<String>,
    owner_username: Option<String>,
    creator: Option<String>,
}

/// Parses a Meta Instagram Messaging webhook JSON payload into normalized recipe events.
pub fn parse_webhook_payload(raw_bytes: &[u8]) -> Result<Vec<ParsedInstagramEvent>, WebhookError> {
    let payload: WebhookPayload = serde_json::from_slice(raw_bytes)?;
    let mut events = Vec::new();

    for entry in payload.entry {
        for item in entry.messaging {
            let Some(message) = item.message else {
                continue;
            };
            if message.is_echo {
                continue;
            }
            let Some(sender) = item.sender else {
                continue;
            };
            let sender_id = sender.id.trim().to_string();
            if sender_id.is_empty() {
                continue;
            }

            if message.is_unsupported {
                events.push(ParsedInstagramEvent::Unsupported {
                    sender_id,
                    mid: message.mid,
                });
                continue;
            }

            let text = clean_non_empty(message.text.as_deref());

            if message.attachments.is_empty() {
                if let Some(text_val) = text {
                    let source_url = extract_first_https_url(&text_val);
                    events.push(ParsedInstagramEvent::Message(InstagramMessageEvent {
                        sender_id,
                        mid: message.mid,
                        source_content_id: None,
                        caption: Some(text_val),
                        source_url,
                        media_url: None,
                        media_kind: MediaKind::Unknown,
                        source_author: None,
                    }));
                }
                continue;
            }

            for attachment in message.attachments {
                let kind = attachment
                    .attachment_type
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                let att_payload = attachment.payload.unwrap_or_default();

                let parsed = build_attachment_event(
                    &sender_id,
                    message.mid.as_deref(),
                    text.as_deref(),
                    &kind,
                    &att_payload,
                );
                if let Some(ev) = parsed {
                    events.push(ParsedInstagramEvent::Message(ev));
                }
            }
        }
    }

    Ok(events)
}

fn build_attachment_event(
    sender_id: &str,
    mid: Option<&str>,
    message_text: Option<&str>,
    attachment_type: &str,
    payload: &AttachmentPayload,
) -> Option<InstagramMessageEvent> {
    let payload_title = clean_non_empty(payload.title.as_deref())
        .or_else(|| clean_non_empty(payload.caption.as_deref()));
    let caption = combine_captions(message_text, payload_title.as_deref());

    let raw_url = clean_non_empty(payload.url.as_deref());
    let permalink = clean_non_empty(payload.permalink.as_deref());
    let explicit_media_url = clean_non_empty(payload.media_url.as_deref());
    let source_content_id = crate::dedup::extract_instagram_content_id(
        payload.reel_video_id.as_ref(),
        payload.ig_post_media_id.as_ref(),
    );

    let source_author = clean_non_empty(payload.author.as_deref())
        .or_else(|| clean_non_empty(payload.owner_username.as_deref()))
        .or_else(|| clean_non_empty(payload.username.as_deref()))
        .or_else(|| clean_non_empty(payload.creator.as_deref()));

    let (mut source_url, media_url, media_kind) = match attachment_type {
        "image" => (permalink, explicit_media_url.or(raw_url), MediaKind::Image),
        "video" => (permalink, explicit_media_url.or(raw_url), MediaKind::Video),
        "ig_reel" | "reel" => {
            classify_reel_or_post_urls(raw_url, permalink, explicit_media_url, MediaKind::Video)
        }
        "ig_post" | "share" | "ig_story_mention" | "story_mention" => {
            let inferred_kind = if payload.reel_video_id.is_some() {
                MediaKind::Video
            } else if let Some(ref u) = raw_url {
                infer_media_kind_from_url(u)
            } else {
                MediaKind::Unknown
            };
            classify_reel_or_post_urls(raw_url, permalink, explicit_media_url, inferred_kind)
        }
        _ => {
            let inferred_kind = raw_url
                .as_deref()
                .map(infer_media_kind_from_url)
                .unwrap_or(MediaKind::Unknown);
            classify_reel_or_post_urls(raw_url, permalink, explicit_media_url, inferred_kind)
        }
    };

    if source_url.is_none() {
        if let Some(txt) = message_text {
            source_url = extract_first_https_url(txt);
        }
    }

    // Keep track of reel/post IDs in debug logs without leaking secrets.
    if payload.reel_video_id.is_some() || payload.ig_post_media_id.is_some() {
        debug!(
            attachment_type,
            has_reel_id = payload.reel_video_id.is_some(),
            has_post_id = payload.ig_post_media_id.is_some(),
            "parsed Instagram media attachment"
        );
    }

    if caption.is_none() && source_url.is_none() && media_url.is_none() {
        return None;
    }

    Some(InstagramMessageEvent {
        sender_id: sender_id.to_string(),
        mid: mid.map(ToOwned::to_owned),
        source_content_id,
        caption,
        source_url,
        media_url,
        media_kind,
        source_author,
    })
}

fn classify_reel_or_post_urls(
    raw_url: Option<String>,
    permalink: Option<String>,
    explicit_media_url: Option<String>,
    default_kind: MediaKind,
) -> (Option<String>, Option<String>, MediaKind) {
    let mut source_url = permalink;
    let mut media_url = explicit_media_url;
    let mut kind = default_kind;

    if let Some(url) = raw_url {
        if is_direct_media_url(&url) {
            if kind == MediaKind::Unknown {
                kind = infer_media_kind_from_url(&url);
            }
            if media_url.is_none() {
                media_url = Some(url);
            }
        } else if is_instagram_permalink(&url) {
            if source_url.is_none() {
                source_url = Some(url);
            }
        } else if source_url.is_none() {
            source_url = Some(url);
        }
    }

    (source_url, media_url, kind)
}

pub fn is_instagram_permalink(url_str: &str) -> bool {
    let Ok(parsed) = Url::parse(url_str) else {
        return false;
    };
    is_instagram_host(parsed.host_str())
}

/// Checks whether a URL is a strict `https://` Instagram permalink eligible for `og:image` HTML fetching.
pub fn is_instagram_https_permalink(url_str: &str) -> bool {
    let Ok(parsed) = Url::parse(url_str) else {
        return false;
    };
    if !is_allowed_instagram_html_url(&parsed) {
        return false;
    }
    let path = parsed.path();
    if path.len() <= 1 {
        return false;
    }
    let lower_path = path.to_ascii_lowercase();
    !(lower_path == "/accounts/login" || lower_path.starts_with("/accounts/login/"))
}

/// Normalizes a strict `https://` Instagram post/reel permalink (`/reel/`, `/reels/`, `/p/`, `/tv/`)
/// into `https://www.instagram.com/<kind>/<shortcode>/embed/captioned/`, rejecting path traversal,
/// query injection, and unsafe shortcodes.
pub fn build_instagram_embed_url(source_url: &str) -> Option<String> {
    let trimmed = source_url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    if !is_instagram_https_permalink(trimmed) {
        return None;
    }

    // Reject raw backslashes, path-traversal, dot segments, or encoded path-separator sequences before URL normalization.
    let (_, without_scheme) = trimmed.split_once("://")?;
    if without_scheme.contains('\\') {
        return None;
    }
    let raw_path = without_scheme
        .split_once('/')
        .map(|(_, rest)| rest.split(['?', '#']).next().unwrap_or(""))
        .unwrap_or("");
    let raw_path_lower = raw_path.to_ascii_lowercase();
    if raw_path_lower.contains("..")
        || raw_path_lower.contains("%2e")
        || raw_path_lower.contains("%2f")
        || raw_path_lower.contains("%5c")
        || raw_path.split('/').any(|seg| seg == ".")
    {
        return None;
    }

    let parsed = Url::parse(trimmed).ok()?;
    let trimmed_path = parsed.path().strip_prefix('/')?;
    let trimmed_path = trimmed_path.strip_suffix('/').unwrap_or(trimmed_path);

    let mut segments = trimmed_path.split('/');
    let raw_kind = segments.next()?;
    let shortcode = segments.next()?;
    if segments.next().is_some() {
        return None;
    }

    let kind = match raw_kind.to_ascii_lowercase().as_str() {
        "reel" | "reels" => "reel",
        "p" => "p",
        "tv" => "tv",
        _ => return None,
    };

    if shortcode.is_empty()
        || shortcode.len() > 64
        || !shortcode
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }

    Some(format!(
        "https://www.instagram.com/{kind}/{shortcode}/embed/captioned/"
    ))
}

/// Checks whether a parsed URL is an allowed `https://` Instagram host (used for initial fetch and redirect hops).
pub(crate) fn is_allowed_instagram_html_url(parsed: &Url) -> bool {
    parsed.scheme() == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.port_or_known_default() == Some(443)
        && is_instagram_host(parsed.host_str())
}

fn is_instagram_host(host: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    matches!(
        host.to_ascii_lowercase().as_str(),
        "instagram.com" | "www.instagram.com" | "m.instagram.com" | "instagr.am"
    )
}

pub(crate) fn is_meta_media_cdn_host(host: &str) -> bool {
    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    ["cdninstagram.com", "fbcdn.net", "fbsbx.com"]
        .iter()
        .any(|suffix| {
            normalized == *suffix
                || normalized
                    .strip_suffix(suffix)
                    .is_some_and(|prefix| prefix.ends_with('.'))
        })
}

pub fn is_direct_media_url(url_str: &str) -> bool {
    let Ok(parsed) = Url::parse(url_str) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or_default();
    if is_meta_media_cdn_host(host) {
        return true;
    }
    let path = parsed.path().to_ascii_lowercase();
    [
        ".mp4", ".mov", ".m4v", ".webm", ".jpg", ".jpeg", ".png", ".webp",
    ]
    .iter()
    .any(|ext| path.ends_with(ext))
}

fn infer_media_kind_from_url(url_str: &str) -> MediaKind {
    let Ok(parsed) = Url::parse(url_str) else {
        return MediaKind::Unknown;
    };
    let path = parsed.path().to_ascii_lowercase();
    if [".mp4", ".mov", ".m4v", ".webm"]
        .iter()
        .any(|ext| path.ends_with(ext))
    {
        return MediaKind::Video;
    }
    if [".jpg", ".jpeg", ".png", ".webp", ".gif"]
        .iter()
        .any(|ext| path.ends_with(ext))
    {
        return MediaKind::Image;
    }
    MediaKind::Unknown
}

fn combine_captions(text: Option<&str>, title: Option<&str>) -> Option<String> {
    match (text, title) {
        (Some(a), Some(b)) if a == b => Some(a.to_string()),
        (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
        (Some(a), None) => Some(a.to_string()),
        (None, Some(b)) => Some(b.to_string()),
        (None, None) => None,
    }
}

fn clean_non_empty(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
}

fn extract_first_https_url(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let candidate = token
            .trim_matches(|c: char| matches!(c, '(' | ')' | '<' | '>' | '"' | '\'' | ',' | '.'));
        if candidate.starts_with("https://") || candidate.starts_with("http://") {
            if let Ok(parsed) = Url::parse(candidate) {
                return Some(parsed.to_string());
            }
        }
    }
    None
}

#[async_trait]
pub trait InstagramMessenger: Send + Sync {
    async fn send_recipe_reply(
        &self,
        recipient_id: &str,
        title: &str,
        recipe_url: &str,
    ) -> Result<(), String>;

    async fn send_duplicate_recipe_reply(
        &self,
        recipient_id: &str,
        title: &str,
        recipe_url: &str,
    ) -> Result<(), String>;
}

/// No-op messenger used when `INSTAGRAM_ACCESS_TOKEN` is not configured.
#[derive(Debug, Default, Clone)]
pub struct NoopInstagramMessenger;

#[async_trait]
impl InstagramMessenger for NoopInstagramMessenger {
    async fn send_recipe_reply(
        &self,
        recipient_id: &str,
        title: &str,
        recipe_url: &str,
    ) -> Result<(), String> {
        debug!(
            recipient_id,
            title, recipe_url, "INSTAGRAM_ACCESS_TOKEN not configured; skipping DM reply"
        );
        Ok(())
    }

    async fn send_duplicate_recipe_reply(
        &self,
        recipient_id: &str,
        title: &str,
        recipe_url: &str,
    ) -> Result<(), String> {
        debug!(
            recipient_id,
            title, recipe_url, "INSTAGRAM_ACCESS_TOKEN not configured; skipping duplicate DM reply"
        );
        Ok(())
    }
}

/// Sends recipe notifications back to the user via the Meta Graph API.
pub struct MetaInstagramMessenger {
    http: reqwest::Client,
    access_token: String,
    graph_api_base: String,
}

impl std::fmt::Debug for MetaInstagramMessenger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetaInstagramMessenger")
            .field("graph_api_base", &self.graph_api_base)
            .field("access_token", &"[REDACTED]")
            .finish()
    }
}

impl MetaInstagramMessenger {
    pub fn new(http: reqwest::Client, access_token: String, graph_api_base: String) -> Self {
        Self {
            http,
            access_token,
            graph_api_base: graph_api_base.trim_end_matches('/').to_string(),
        }
    }

    async fn send_text_message(&self, recipient_id: &str, text: String) -> Result<(), String> {
        let endpoint = format!("{}/me/messages", self.graph_api_base);
        let body = serde_json::json!({
            "recipient": { "id": recipient_id },
            "message": { "text": text }
        });

        let response = self
            .http
            .post(&endpoint)
            .bearer_auth(&self.access_token)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("failed to send Instagram DM request: {e}"))?;

        if !response.status().is_success() {
            let status = response.status();
            let err_text = response.text().await.unwrap_or_default();
            return Err(format!("Instagram Graph API returned {status}: {err_text}"));
        }

        Ok(())
    }
}

#[async_trait]
impl InstagramMessenger for MetaInstagramMessenger {
    async fn send_recipe_reply(
        &self,
        recipient_id: &str,
        title: &str,
        recipe_url: &str,
    ) -> Result<(), String> {
        let text = format!("レシピをまとめました！\n「{title}」\n{recipe_url}");
        self.send_text_message(recipient_id, text).await
    }

    async fn send_duplicate_recipe_reply(
        &self,
        recipient_id: &str,
        title: &str,
        recipe_url: &str,
    ) -> Result<(), String> {
        let text = format!("この投稿はすでにレシピ登録済みです！\n「{title}」\n{recipe_url}");
        self.send_text_message(recipient_id, text).await
    }
}
