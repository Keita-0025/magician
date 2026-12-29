use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use reqwest::redirect::Policy;
use serde::Deserialize;
use serde_json::{json, Value};
use thiserror::Error;
use tracing::warn;
use url::{Host, Url};

use crate::domain::{
    clean_opt_str, normalize_tags, ExtractedRecipe, Ingredient, RecipeStep, DEFAULT_SERVINGS,
};

const MAX_REDIRECT_HOPS: usize = 5;

const SYSTEM_INSTRUCTION: &str = "\
あなたは家庭料理に精通した日本語のレシピ整理アシスタントです。\
与えられたSNS投稿のキャプション・URLヒント・画像・動画から、作りやすい実用的なレシピをJSON形式で構造化してください。\
\n著作権と安全に関する厳守事項:\
\n1. 元のキャプションや投稿文をそのまま転載・丸写しせず、手順や要約は必ず簡潔で分かりやすいオリジナルの表現に書き直すこと。\
\n2. 元データに材料・分量・調理手順が含まれている場合は、その内容をもとに正確に整理し、`is_generated_recipe` を `false` にすること。\
\n3. 元データに料理名・完成写真・短い映像しかなく、具体的な分量や手順が不足している場合は、再現性の高い美味しいレシピを補完・再構成し、`is_generated_recipe` を `true` にすること。\
\n4. 分量（`amount`）は計算しやすい数値（例: 0.5, 1, 200）とし、適量・少々など数値化できない場合は `amount` を `null`、`unit` に「適量」「少々」を入れること。\
\n5. `servings` は正の数値（不明なら 2）とし、`steps` は 1 から始まる連番にすること。\
\n6. 出力は必ず指定されたJSONスキーマに厳密に従うこと。\
\n7. 動画入力時は、動画の中で完成した料理が一番おいしそうに映っていて、できれば文字テロップが少ない綺麗なカットの秒数（例: 18.5）を優先して `cover_timestamp_seconds` に返すこと。完成カットが見つからない場合や、静止画・テキストのみの場合は `null` にすること。";

#[derive(Debug, Error)]
pub enum AiError {
    #[error("AI configuration error: {0}")]
    Config(String),
    #[error("HTTP request failed: {0}")]
    Http(String),
    #[error("invalid AI response: {0}")]
    InvalidResponse(String),
    #[error("media fetch failed: {0}")]
    MediaFetch(String),
    #[error("media URL blocked by SSRF guard: {0}")]
    SsrfBlocked(String),
    #[error("media payload exceeds maximum allowed size ({0} bytes)")]
    PayloadTooLarge(usize),
}

impl AiError {
    /// Returns a safe, user-facing Japanese error message that never exposes raw upstream bodies.
    pub fn user_facing_message(&self) -> &'static str {
        match self {
            Self::PayloadTooLarge(_) => {
                "動画・画像のサイズが大きすぎるため解析できませんでした。短い動画や別の画像でお試しください。"
            }
            Self::SsrfBlocked(_) => {
                "指定されたメディアURLはセキュリティ上の制限により読み込めませんでした。"
            }
            Self::MediaFetch(_) => {
                "メディアの取得に失敗しました。URLの有効期限切れやアクセス制限の可能性があります。"
            }
            Self::Config(_) => {
                "AI解析の設定が未完了のため処理できませんでした。しばらくしてから再度お試しください。"
            }
            Self::Http(_) | Self::InvalidResponse(_) => {
                "AIによるレシピ解析に失敗しました。しばらく時間をおいて再度お試しください。"
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct TextExtractionRequest {
    pub caption: Option<String>,
    pub source_url: Option<String>,
    pub source_author: Option<String>,
}

/// Ephemeral media bytes held strictly in memory for the duration of Stage 2 enrichment.
/// Never persisted to disk or database.
#[derive(Clone)]
pub struct TemporaryMedia {
    pub bytes: Vec<u8>,
    pub mime_type: String,
}

impl fmt::Debug for TemporaryMedia {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TemporaryMedia")
            .field("byte_len", &self.bytes.len())
            .field("mime_type", &self.mime_type)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct MediaEnrichmentRequest {
    pub caption: Option<String>,
    pub source_url: Option<String>,
    pub source_author: Option<String>,
    pub stage1_draft: Option<ExtractedRecipe>,
    pub media: TemporaryMedia,
}

#[async_trait]
pub trait RecipeAiClient: Send + Sync {
    async fn extract_from_text(
        &self,
        input: &TextExtractionRequest,
    ) -> Result<ExtractedRecipe, AiError>;

    async fn enrich_with_media(
        &self,
        input: &MediaEnrichmentRequest,
    ) -> Result<ExtractedRecipe, AiError>;
}

#[async_trait]
pub trait MediaFetcher: Send + Sync {
    async fn fetch_temporary(&self, url: &str) -> Result<TemporaryMedia, AiError>;

    /// Fetches a video resolved from an Instagram embed page.
    /// Production implementations enforce Meta CDN host + HTTPS port 443 on every redirect hop.
    async fn fetch_embed_video(&self, url: &str) -> Result<TemporaryMedia, AiError> {
        self.fetch_temporary(url).await
    }
}

/// HTTPS-only media fetcher with SSRF protection (per-hop DNS pinning) and strict in-memory size limits.
#[derive(Clone)]
pub struct HttpMediaFetcher {
    max_bytes: usize,
}

impl HttpMediaFetcher {
    pub fn new(max_bytes: usize) -> Result<Self, AiError> {
        Ok(Self { max_bytes })
    }
}

/// Checks whether an IP address is loopback, private, link-local, or otherwise non-public.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    // "This network" (0.0.0.0/8)
    a == 0
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Shared address space / CGNAT (100.64.0.0/10)
        || (a == 100 && (64..=127).contains(&b))
        // IETF protocol assignments (192.0.0.0/24)
        || (a == 192 && b == 0 && c == 0)
        // Benchmarking (198.18.0.0/15)
        || (a == 198 && (b == 18 || b == 19))
        // Reserved / Future use (240.0.0.0/4)
        || a >= 240
}

fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    // IPv4-mapped IPv6 addresses (::ffff:0:0/96)
    if let Some(mapped_v4) = ip.to_ipv4_mapped() {
        return is_blocked_ipv4(mapped_v4);
    }
    // Deprecated IPv4-compatible IPv6 addresses (::/96)
    if ip.to_ipv4().is_some() {
        return true;
    }
    let segments = ip.segments();
    let seg0 = segments[0];
    let seg1 = segments[1];
    let seg2 = segments[2];
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Unique local (fc00::/7)
        || (seg0 & 0xfe00) == 0xfc00
        // Link-local unicast (fe80::/10)
        || (seg0 & 0xffc0) == 0xfe80
        // Deprecated site-local (fec0::/10)
        || (seg0 & 0xffc0) == 0xfec0
        // Documentation (2001:db8::/32)
        || (seg0 == 0x2001 && seg1 == 0x0db8)
        // Teredo tunneling (2001:0000::/32)
        || (seg0 == 0x2001 && seg1 == 0x0000)
        // 6to4 tunneling (2002::/16)
        || seg0 == 0x2002
        // NAT64 well-known prefix (64:ff9b::/96)
        || (seg0 == 0x0064
            && seg1 == 0xff9b
            && seg2 == 0
            && segments[3] == 0
            && segments[4] == 0
            && segments[5] == 0)
        // NAT64 local-use prefix (64:ff9b:1::/48)
        || (seg0 == 0x0064 && seg1 == 0xff9b && seg2 == 0x0001)
}

/// Checks whether a domain name refers to a local or internal hostname.
pub(crate) fn is_blocked_hostname(domain: &str) -> bool {
    let lower = domain.trim_end_matches('.').to_ascii_lowercase();
    lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower == "metadata.google.internal"
}

/// Validates that a media URL uses HTTPS, does not target local/internal hostnames,
/// and resolves exclusively to public IP addresses. Returns the parsed URL and all
/// validated socket addresses for DNS pinning.
pub async fn validate_media_url(raw_url: &str) -> Result<(Url, Vec<SocketAddr>), AiError> {
    let parsed =
        Url::parse(raw_url).map_err(|e| AiError::SsrfBlocked(format!("invalid URL: {e}")))?;

    if parsed.scheme() != "https" {
        return Err(AiError::SsrfBlocked(format!(
            "only https URLs are allowed (got {})",
            parsed.scheme()
        )));
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AiError::SsrfBlocked(
            "credentials in media URL are not allowed".to_string(),
        ));
    }

    let Some(host) = parsed.host() else {
        return Err(AiError::SsrfBlocked("missing host in URL".to_string()));
    };

    let port = parsed.port_or_known_default().unwrap_or(443);

    let resolved_addrs = match host {
        Host::Ipv4(v4) => {
            if is_blocked_ipv4(v4) {
                return Err(AiError::SsrfBlocked(format!("blocked IPv4 target: {v4}")));
            }
            vec![SocketAddr::new(IpAddr::V4(v4), port)]
        }
        Host::Ipv6(v6) => {
            if is_blocked_ipv6(v6) {
                return Err(AiError::SsrfBlocked(format!("blocked IPv6 target: {v6}")));
            }
            vec![SocketAddr::new(IpAddr::V6(v6), port)]
        }
        Host::Domain(domain) => {
            if is_blocked_hostname(domain) {
                return Err(AiError::SsrfBlocked(format!(
                    "blocked local/internal hostname: {domain}"
                )));
            }

            let addrs = tokio::net::lookup_host((domain, port))
                .await
                .map_err(|e| AiError::MediaFetch(format!("DNS lookup failed for {domain}: {e}")))?;

            let mut validated = Vec::new();
            for addr in addrs {
                if is_blocked_ip(addr.ip()) {
                    return Err(AiError::SsrfBlocked(format!(
                        "hostname {domain} resolved to blocked IP {}",
                        addr.ip()
                    )));
                }
                validated.push(addr);
            }
            if validated.is_empty() {
                return Err(AiError::MediaFetch(format!(
                    "DNS lookup returned no addresses for {domain}"
                )));
            }
            validated
        }
    };

    Ok((parsed, resolved_addrs))
}

pub(crate) struct FetchedPayload {
    pub bytes: Vec<u8>,
    pub content_type: Option<String>,
    pub final_url: Url,
    pub status: u16,
}

/// Fetches an HTTPS resource in memory with per-hop DNS pinning, private-IP blocking,
/// redirect validation, optional custom hop policy, optional User-Agent, and strict size/timeout caps.
pub(crate) async fn fetch_https_pinned<F>(
    url: &str,
    max_bytes: usize,
    timeout: Duration,
    connect_timeout: Duration,
    user_agent: Option<&str>,
    validate_hop: F,
) -> Result<FetchedPayload, AiError>
where
    F: Fn(&Url) -> Result<(), AiError>,
{
    let initial_parsed =
        Url::parse(url).map_err(|e| AiError::SsrfBlocked(format!("invalid URL: {e}")))?;
    validate_hop(&initial_parsed)?;

    let deadline = tokio::time::Instant::now() + timeout;
    let remaining_or_timeout = || -> Result<Duration, AiError> {
        deadline
            .checked_duration_since(tokio::time::Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| AiError::MediaFetch("request timed out".to_string()))
    };

    let (mut current_url, mut resolved_addrs) =
        tokio::time::timeout(remaining_or_timeout()?, validate_media_url(url))
            .await
            .map_err(|_| AiError::MediaFetch("DNS lookup timed out".to_string()))??;

    for hop in 0..=MAX_REDIRECT_HOPS {
        let remaining = remaining_or_timeout()?;
        let mut builder = reqwest::Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .timeout(remaining)
            .connect_timeout(connect_timeout.min(remaining));

        if let Some(Host::Domain(domain)) = current_url.host() {
            builder = builder.resolve_to_addrs(domain, &resolved_addrs);
        }

        let hop_client = builder.build().map_err(|e| {
            AiError::Config(format!("failed to build pinned media HTTP client: {e}"))
        })?;

        let mut req = hop_client.get(current_url.clone());
        if let Some(ua) = user_agent {
            req = req.header(reqwest::header::USER_AGENT, ua);
        }

        let mut response = req.send().await.map_err(|e| {
            let host = current_url.host_str().unwrap_or("<missing>");
            AiError::MediaFetch(format!("request failed for {host}: {}", e.without_url()))
        })?;

        if response.status().is_redirection() {
            if hop == MAX_REDIRECT_HOPS {
                return Err(AiError::MediaFetch("too many redirects".to_string()));
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    AiError::MediaFetch("redirect missing Location header".to_string())
                })?;
            let next = current_url
                .join(location)
                .map_err(|e| AiError::SsrfBlocked(format!("invalid redirect URL: {e}")))?;
            validate_hop(&next)?;
            let (next_url, next_addrs) =
                tokio::time::timeout(remaining_or_timeout()?, validate_media_url(next.as_str()))
                    .await
                    .map_err(|_| AiError::MediaFetch("DNS lookup timed out".to_string()))??;
            current_url = next_url;
            resolved_addrs = next_addrs;
            continue;
        }

        let status = response.status();
        if !status.is_success() {
            return Err(AiError::MediaFetch(format!(
                "media server returned HTTP {}",
                status
            )));
        }

        if let Some(content_len) = response.content_length() {
            if content_len > max_bytes as u64 {
                return Err(AiError::PayloadTooLarge(max_bytes));
            }
        }

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|ct| ct.split(';').next())
            .map(str::trim)
            .filter(|ct| !ct.is_empty())
            .map(ToOwned::to_owned);

        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| {
            let host = current_url.host_str().unwrap_or("<missing>");
            AiError::MediaFetch(format!(
                "failed reading media stream from {host}: {}",
                e.without_url()
            ))
        })? {
            if bytes.len().saturating_add(chunk.len()) > max_bytes {
                return Err(AiError::PayloadTooLarge(max_bytes));
            }
            bytes.extend_from_slice(&chunk);
        }

        if bytes.is_empty() {
            return Err(AiError::MediaFetch("media payload was empty".to_string()));
        }

        return Ok(FetchedPayload {
            bytes,
            content_type,
            final_url: current_url,
            status: status.as_u16(),
        });
    }

    Err(AiError::MediaFetch("too many redirects".to_string()))
}

#[async_trait]
impl MediaFetcher for HttpMediaFetcher {
    async fn fetch_temporary(&self, url: &str) -> Result<TemporaryMedia, AiError> {
        let fetched = fetch_https_pinned(
            url,
            self.max_bytes,
            Duration::from_secs(30),
            Duration::from_secs(10),
            None,
            |_| Ok(()),
        )
        .await?;

        let mime_type = fetched
            .content_type
            .unwrap_or_else(|| guess_mime_from_url(&fetched.final_url));

        Ok(TemporaryMedia {
            bytes: fetched.bytes,
            mime_type,
        })
    }

    async fn fetch_embed_video(&self, url: &str) -> Result<TemporaryMedia, AiError> {
        let fetched = fetch_https_pinned(
            url,
            self.max_bytes,
            Duration::from_secs(30),
            Duration::from_secs(10),
            None,
            |hop_url| {
                if crate::thumbnail::is_allowed_embed_video_url(hop_url.as_str()) {
                    Ok(())
                } else {
                    Err(AiError::SsrfBlocked(format!(
                        "disallowed Instagram embed video redirect target: {}",
                        hop_url.host_str().unwrap_or("<missing>")
                    )))
                }
            },
        )
        .await?;

        let mime_type = fetched
            .content_type
            .unwrap_or_else(|| guess_mime_from_url(&fetched.final_url));

        Ok(TemporaryMedia {
            bytes: fetched.bytes,
            mime_type,
        })
    }
}

fn guess_mime_from_url(url: &Url) -> String {
    let path = url.path().to_ascii_lowercase();
    if path.ends_with(".mp4") || path.ends_with(".m4v") {
        "video/mp4".to_string()
    } else if path.ends_with(".mov") {
        "video/quicktime".to_string()
    } else if path.ends_with(".webm") {
        "video/webm".to_string()
    } else if path.ends_with(".png") {
        "image/png".to_string()
    } else if path.ends_with(".webp") {
        "image/webp".to_string()
    } else if path.ends_with(".jpg") || path.ends_with(".jpeg") {
        "image/jpeg".to_string()
    } else {
        "application/octet-stream".to_string()
    }
}

/// Google Gemini API client supporting text extraction (Stage 1) and multimodal enrichment (Stage 2).
#[derive(Clone)]
pub struct GeminiClient {
    http: reqwest::Client,
    api_key: Option<String>,
    text_model: String,
    media_model: String,
    api_base: String,
}

impl fmt::Debug for GeminiClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiClient")
            .field("api_key_configured", &self.api_key.is_some())
            .field("text_model", &self.text_model)
            .field("media_model", &self.media_model)
            .field("api_base", &self.api_base)
            .finish()
    }
}

impl GeminiClient {
    pub fn new(
        http: reqwest::Client,
        api_key: Option<String>,
        text_model: String,
        media_model: String,
        api_base: String,
    ) -> Self {
        Self {
            http,
            api_key,
            text_model,
            media_model,
            api_base: api_base.trim_end_matches('/').to_string(),
        }
    }

    async fn generate_recipe_json(
        &self,
        model: &str,
        parts: Vec<Value>,
    ) -> Result<ExtractedRecipe, AiError> {
        let api_key = self
            .api_key
            .as_deref()
            .filter(|k| !k.is_empty())
            .ok_or_else(|| AiError::Config("GEMINI_API_KEY is not configured".to_string()))?;

        let endpoint = format!("{}/models/{model}:generateContent", self.api_base);
        let body = json!({
            "systemInstruction": {
                "parts": [{ "text": SYSTEM_INSTRUCTION }]
            },
            "contents": [{
                "role": "user",
                "parts": parts
            }],
            "generationConfig": {
                "temperature": 0.2,
                "responseMimeType": "application/json",
                "responseSchema": recipe_response_schema()
            }
        });

        let response = self
            .http
            .post(&endpoint)
            .header("x-goog-api-key", api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                warn!(model, error = %e, "Gemini API HTTP transport error");
                AiError::Http("Gemini API request failed".to_string())
            })?;

        let status = response.status();
        let text = response.text().await.map_err(|e| {
            warn!(model, status = %status, error = %e, "failed reading Gemini response body");
            AiError::Http("failed reading Gemini response body".to_string())
        })?;

        if !status.is_success() {
            warn!(
                model,
                status = %status,
                body = %truncate_error(&text, 400),
                "Gemini API returned non-success HTTP status"
            );
            return Err(AiError::Http(format!(
                "Gemini API returned HTTP {}",
                status.as_u16()
            )));
        }

        let envelope: GeminiResponseEnvelope = serde_json::from_str(&text).map_err(|e| {
            warn!(
                model,
                error = %e,
                body = %truncate_error(&text, 400),
                "failed decoding Gemini response envelope"
            );
            AiError::InvalidResponse("failed decoding Gemini envelope".to_string())
        })?;

        let raw_json = envelope
            .candidates
            .into_iter()
            .flat_map(|c| c.content.map(|ct| ct.parts).unwrap_or_default())
            .filter_map(|p| p.text)
            .find(|t| !t.trim().is_empty())
            .ok_or_else(|| {
                warn!(model, "Gemini response contained no text candidate");
                AiError::InvalidResponse("Gemini response contained no text candidate".to_string())
            })?;

        parse_and_validate_gemini_response(&raw_json).map_err(|e| {
            warn!(
                model,
                error = %e,
                body = %truncate_error(&raw_json, 400),
                "failed parsing structured recipe JSON from Gemini"
            );
            AiError::InvalidResponse("invalid recipe JSON from Gemini".to_string())
        })
    }
}

#[async_trait]
impl RecipeAiClient for GeminiClient {
    async fn extract_from_text(
        &self,
        input: &TextExtractionRequest,
    ) -> Result<ExtractedRecipe, AiError> {
        let mut prompt = String::from("以下の投稿情報からレシピを整理・構成してください。\n");
        if let Some(author) = &input.source_author {
            prompt.push_str(&format!("投稿者: {author}\n"));
        }
        if let Some(url) = &input.source_url {
            prompt.push_str(&format!("参照URL: {url}\n"));
        }
        if let Some(caption) = &input.caption {
            prompt.push_str(&format!("キャプション・メモ:\n{caption}\n"));
        }

        let mut recipe = self
            .generate_recipe_json(&self.text_model, vec![json!({ "text": prompt })])
            .await?;
        recipe.cover_timestamp_seconds = None;
        Ok(recipe)
    }

    async fn enrich_with_media(
        &self,
        input: &MediaEnrichmentRequest,
    ) -> Result<ExtractedRecipe, AiError> {
        let mut prompt = String::from(
            "添付された画像・動画の内容を確認し、キャプションや下書きの不足・誤りを補完して完成版レシピを作成してください。\n",
        );
        if input
            .media
            .mime_type
            .trim()
            .to_ascii_lowercase()
            .starts_with("video/")
        {
            prompt.push_str(
                "動画の中で完成した料理が一番おいしそうに映っていて、できれば文字テロップが少ない綺麗なカットの秒数（例: 18.5）を優先して `cover_timestamp_seconds` に返してください。完成カットが見つからない場合は `null` にしてください。\n",
            );
        } else {
            prompt.push_str(
                "静止画入力のため `cover_timestamp_seconds` は `null` にしてください。\n",
            );
        }
        if let Some(author) = &input.source_author {
            prompt.push_str(&format!("投稿者: {author}\n"));
        }
        if let Some(url) = &input.source_url {
            prompt.push_str(&format!("参照URL: {url}\n"));
        }
        if let Some(caption) = &input.caption {
            prompt.push_str(&format!("キャプション・メモ:\n{caption}\n"));
        }
        if let Some(draft) = &input.stage1_draft {
            if let Ok(draft_json) = serde_json::to_string_pretty(draft) {
                prompt.push_str(&format!(
                    "テキスト解析の下書き（動画・画像で確認した内容で上書き・補強してください）:\n{draft_json}\n"
                ));
            }
        }

        let encoded = BASE64_STANDARD.encode(&input.media.bytes);
        let parts = vec![
            json!({ "text": prompt }),
            json!({
                "inlineData": {
                    "mimeType": input.media.mime_type,
                    "data": encoded
                }
            }),
        ];

        self.generate_recipe_json(&self.media_model, parts).await
    }
}

fn recipe_response_schema() -> Value {
    json!({
        "type": "OBJECT",
        "properties": {
            "title": { "type": "STRING" },
            "summary": { "type": "STRING" },
            "servings": { "type": "NUMBER" },
            "cook_time_minutes": { "type": "INTEGER", "nullable": true },
            "tags": {
                "type": "ARRAY",
                "items": { "type": "STRING" }
            },
            "ingredients": {
                "type": "ARRAY",
                "items": {
                    "type": "OBJECT",
                    "properties": {
                        "name": { "type": "STRING" },
                        "amount": { "type": "NUMBER", "nullable": true },
                        "unit": { "type": "STRING" },
                        "note": { "type": "STRING", "nullable": true },
                        "group": { "type": "STRING", "nullable": true }
                    },
                    "required": ["name", "unit"]
                }
            },
            "steps": {
                "type": "ARRAY",
                "items": {
                    "type": "OBJECT",
                    "properties": {
                        "order": { "type": "INTEGER" },
                        "instruction": { "type": "STRING" },
                        "tip": { "type": "STRING", "nullable": true }
                    },
                    "required": ["order", "instruction"]
                }
            },
            "is_generated_recipe": { "type": "BOOLEAN" },
            "cover_timestamp_seconds": { "type": "NUMBER", "nullable": true }
        },
        "required": [
            "title",
            "summary",
            "servings",
            "tags",
            "ingredients",
            "steps",
            "is_generated_recipe"
        ]
    })
}

#[derive(Debug, Deserialize)]
struct GeminiResponseEnvelope {
    #[serde(default)]
    candidates: Vec<GeminiCandidate>,
}

#[derive(Debug, Deserialize)]
struct GeminiCandidate {
    content: Option<GeminiContent>,
}

#[derive(Debug, Deserialize)]
struct GeminiContent {
    #[serde(default)]
    parts: Vec<GeminiPart>,
}

#[derive(Debug, Deserialize)]
struct GeminiPart {
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawExtractedRecipe {
    #[serde(default)]
    title: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    servings: Option<f64>,
    #[serde(default)]
    cook_time_minutes: Option<i64>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    ingredients: Vec<RawIngredient>,
    #[serde(default)]
    steps: Vec<RawStep>,
    #[serde(default)]
    is_generated_recipe: bool,
    #[serde(default)]
    cover_timestamp_seconds: Option<Value>,
}

/// Maximum accepted timestamp hint (in seconds) for automatic video thumbnail extraction.
pub const MAX_COVER_TIMESTAMP_SECONDS: f64 = 600.0;

/// Sanitizes an optional video timestamp hint, keeping only finite values within `0.0..=600.0`.
pub fn sanitize_cover_timestamp_seconds(raw: Option<f64>) -> Option<f64> {
    raw.filter(|v| v.is_finite() && (0.0..=MAX_COVER_TIMESTAMP_SECONDS).contains(v))
        .map(|v| if v == 0.0 { 0.0 } else { v })
}

#[derive(Debug, Deserialize)]
struct RawIngredient {
    #[serde(default)]
    name: String,
    #[serde(default)]
    amount: Option<f64>,
    #[serde(default)]
    unit: String,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    group: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawStep {
    #[serde(default)]
    #[allow(dead_code)]
    order: Option<u32>,
    #[serde(default)]
    instruction: String,
    #[serde(default)]
    tip: Option<String>,
}

/// Parses and normalizes raw Gemini JSON output (including optional markdown fences).
pub fn parse_and_validate_gemini_response(raw_json: &str) -> Result<ExtractedRecipe, AiError> {
    let cleaned = strip_markdown_json_fence(raw_json);
    let parsed: RawExtractedRecipe = serde_json::from_str(cleaned)
        .map_err(|e| AiError::InvalidResponse(format!("invalid recipe JSON: {e}")))?;

    let title = parsed.title.trim().to_string();
    if title.is_empty() {
        return Err(AiError::InvalidResponse(
            "extracted recipe title must not be empty".to_string(),
        ));
    }

    let summary = parsed.summary.trim().to_string();

    let servings = match parsed.servings {
        Some(v) if v.is_finite() && v > 0.0 => v,
        _ => DEFAULT_SERVINGS,
    };

    let cook_time_minutes = parsed.cook_time_minutes.and_then(|m| {
        if m > 0 && m <= i64::from(i32::MAX) {
            u32::try_from(m).ok()
        } else {
            None
        }
    });

    let tags = normalize_tags(&parsed.tags);

    let ingredients: Vec<Ingredient> = parsed
        .ingredients
        .into_iter()
        .filter_map(|ing| {
            let name = ing.name.trim();
            if name.is_empty() {
                return None;
            }
            let amount = ing.amount.filter(|a| a.is_finite() && *a > 0.0);
            Some(Ingredient {
                name: name.to_string(),
                amount,
                unit: ing.unit.trim().to_string(),
                note: clean_opt_str(ing.note.as_deref()),
                group: clean_opt_str(ing.group.as_deref()),
            })
        })
        .collect();

    let steps: Vec<RecipeStep> = parsed
        .steps
        .into_iter()
        .filter_map(|s| {
            let instruction = s.instruction.trim();
            if instruction.is_empty() {
                return None;
            }
            Some(RecipeStep {
                order: 0,
                instruction: instruction.to_string(),
                tip: clean_opt_str(s.tip.as_deref()),
            })
        })
        .enumerate()
        .map(|(idx, mut step)| {
            step.order = (idx + 1) as u32;
            step
        })
        .collect();

    let cover_timestamp_seconds = sanitize_cover_timestamp_seconds(
        parsed
            .cover_timestamp_seconds
            .as_ref()
            .and_then(Value::as_f64),
    );

    Ok(ExtractedRecipe {
        title,
        summary,
        servings,
        cook_time_minutes,
        tags,
        ingredients,
        steps,
        is_generated_recipe: parsed.is_generated_recipe,
        cover_timestamp_seconds,
    })
}

fn strip_markdown_json_fence(input: &str) -> &str {
    let trimmed = input.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let without_lang = if let Some(newline_pos) = rest.find('\n') {
            &rest[newline_pos + 1..]
        } else {
            rest
        };
        if let Some(inner) = without_lang.strip_suffix("```") {
            return inner.trim();
        }
        return without_lang.trim();
    }
    trimmed
}

fn truncate_error(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}
