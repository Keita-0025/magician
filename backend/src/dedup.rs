use sha2::{Digest, Sha256};
use url::{form_urlencoded, Url};

/// Minimum character count of a whitespace-normalized caption required to use it as a
/// fallback deduplication fingerprint (short labels/notes are excluded to avoid false positives).
pub const MIN_CAPTION_FINGERPRINT_CHARS: usize = 24;

/// Canonical ingress deduplication keys derived from a recipe submission.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceDedupKeys {
    pub source_content_id: Option<String>,
    pub normalized_source_url: Option<String>,
    pub source_fingerprint: Option<String>,
}

impl SourceDedupKeys {
    pub fn is_empty(&self) -> bool {
        self.source_content_id.is_none()
            && self.normalized_source_url.is_none()
            && self.source_fingerprint.is_none()
    }
}

/// Extracts a canonical Instagram content identifier from webhook attachment payload IDs.
///
/// Priority order when both are present: `reel_video_id` (`ig:reel:<id>`) before
/// `ig_post_media_id` (`ig:post:<id>`). Both JSON string and integer values are accepted.
pub fn extract_instagram_content_id(
    reel_video_id: Option<&serde_json::Value>,
    ig_post_media_id: Option<&serde_json::Value>,
) -> Option<String> {
    if let Some(id) = extract_json_id(reel_video_id) {
        return Some(format!("ig:reel:{id}"));
    }
    if let Some(id) = extract_json_id(ig_post_media_id) {
        return Some(format!("ig:post:{id}"));
    }
    None
}

fn extract_json_id(value: Option<&serde_json::Value>) -> Option<String> {
    let val = value?;
    match val {
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.bytes().all(|b| b == b'0')
            {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        serde_json::Value::Number(n) => n.as_u64().filter(|&u| u > 0).map(|u| u.to_string()),
        _ => None,
    }
}

/// Builds deduplication keys for an Instagram webhook message event.
pub fn build_webhook_dedup_keys(
    source_content_id: Option<&str>,
    source_url: Option<&str>,
    caption: Option<&str>,
    source_author: Option<&str>,
) -> SourceDedupKeys {
    let content_id = clean_non_empty(source_content_id);
    let normalized_url = source_url.and_then(normalize_source_url);

    let fingerprint = if content_id.is_none() && normalized_url.is_none() {
        caption.and_then(|c| compute_caption_fingerprint(source_author, c))
    } else {
        None
    };

    SourceDedupKeys {
        source_content_id: content_id,
        normalized_source_url: normalized_url,
        source_fingerprint: fingerprint,
    }
}

/// Builds deduplication keys for a manual Web ingest request.
pub fn build_manual_ingest_dedup_keys(
    source_url: Option<&str>,
    caption: Option<&str>,
    source_author: Option<&str>,
    decoded_image_bytes: Option<&[u8]>,
) -> SourceDedupKeys {
    let normalized_url = source_url
        .and_then(normalize_source_url)
        .or_else(|| caption.and_then(normalize_standalone_url_caption));

    let fingerprint = if normalized_url.is_none() {
        match caption {
            Some(c) => compute_caption_fingerprint(source_author, c),
            None => decoded_image_bytes.and_then(compute_image_fingerprint),
        }
    } else {
        None
    };

    SourceDedupKeys {
        source_content_id: None,
        normalized_source_url: normalized_url,
        source_fingerprint: fingerprint,
    }
}

/// Normalizes a source URL for deduplication.
///
/// - Temporary Instagram/Meta CDN media URLs (`cdninstagram.com`, `fbcdn.net`, `fbsbx.com`)
///   return `None` because their signed query tokens rotate per delivery.
/// - Instagram post/reel/tv URLs are canonicalized to `https://www.instagram.com/p/<shortcode>/`
///   while preserving the exact case of `<shortcode>`.
/// - General `http(s)` URLs have scheme/host lowercased, fragments stripped, trailing slashes
///   normalized, common tracking parameters removed, and remaining query parameters sorted.
pub fn normalize_source_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut parsed = Url::parse(trimmed).ok()?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return None;
    }

    let raw_host = parsed.host_str()?;
    let host_has_trailing_dot = raw_host.ends_with('.');
    let host = raw_host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || is_ephemeral_cdn_host(&host) {
        return None;
    }

    if is_instagram_web_host(&host) {
        if let Some(shortcode) = extract_instagram_shortcode(&parsed) {
            return Some(format!("https://www.instagram.com/p/{shortcode}/"));
        }
    }

    parsed.set_fragment(None);

    // Normalize non-root path by removing trailing slashes.
    let path = parsed.path().to_string();
    if path.len() > 1 {
        let stripped = path.trim_end_matches('/');
        if stripped.is_empty() {
            parsed.set_path("/");
        } else if stripped != path {
            parsed.set_path(stripped);
        }
    }

    // Filter out common tracking query parameters and sort the remaining pairs deterministically.
    let mut kept_pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| !is_tracking_query_param(k))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    if kept_pairs.is_empty() {
        parsed.set_query(None);
    } else {
        kept_pairs.sort();
        let mut serializer = form_urlencoded::Serializer::new(String::new());
        for (k, v) in kept_pairs {
            serializer.append_pair(&k, &v);
        }
        let encoded = serializer.finish();
        parsed.set_query(Some(&encoded));
    }

    // Remove trailing dot from FQDN host if present so `example.com.` matches `example.com`.
    if host_has_trailing_dot {
        let _ = parsed.set_host(Some(&host));
    }

    Some(parsed.to_string())
}

fn normalize_standalone_url_caption(caption: &str) -> Option<String> {
    let trimmed = caption.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    normalize_source_url(trimmed)
}

fn is_ephemeral_cdn_host(host: &str) -> bool {
    matches_domain(host, "cdninstagram.com")
        || matches_domain(host, "fbcdn.net")
        || matches_domain(host, "fbsbx.com")
}

fn matches_domain(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn is_instagram_web_host(host: &str) -> bool {
    matches!(
        host,
        "instagram.com" | "www.instagram.com" | "m.instagram.com" | "instagr.am"
    )
}

fn extract_instagram_shortcode(parsed: &Url) -> Option<String> {
    let segments: Vec<&str> = parsed
        .path_segments()?
        .filter(|seg| !seg.is_empty())
        .collect();

    let shortcode = match segments.as_slice() {
        [kind, code, ..] if is_instagram_post_kind(kind) => Some(*code),
        [user, kind, code, ..]
            if !is_reserved_instagram_segment(user) && is_instagram_post_kind(kind) =>
        {
            Some(*code)
        }
        _ => None,
    }?;

    if is_valid_instagram_shortcode(shortcode) {
        Some(shortcode.to_string())
    } else {
        None
    }
}

fn is_instagram_post_kind(segment: &str) -> bool {
    matches!(
        segment.to_ascii_lowercase().as_str(),
        "p" | "reel" | "reels" | "tv"
    )
}

fn is_reserved_instagram_segment(segment: &str) -> bool {
    matches!(
        segment.to_ascii_lowercase().as_str(),
        "share"
            | "explore"
            | "accounts"
            | "stories"
            | "direct"
            | "api"
            | "developer"
            | "about"
            | "legal"
    )
}

fn is_reserved_instagram_shortcode(code: &str) -> bool {
    matches!(
        code.to_ascii_lowercase().as_str(),
        "audio"
            | "videos"
            | "embed"
            | "media"
            | "tags"
            | "locations"
            | "share"
            | "explore"
            | "accounts"
            | "stories"
            | "direct"
    )
}

fn is_valid_instagram_shortcode(code: &str) -> bool {
    !code.is_empty()
        && !is_reserved_instagram_shortcode(code)
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_tracking_query_param(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.starts_with("utm_")
        || matches!(
            lower.as_str(),
            "igsh"
                | "igshid"
                | "fbclid"
                | "gclid"
                | "si"
                | "msclkid"
                | "yclid"
                | "mc_cid"
                | "mc_eid"
        )
}

/// Normalizes a caption by collapsing consecutive whitespace and newlines into single spaces.
pub fn normalize_caption(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Computes a SHA-256 fallback fingerprint from optional author + normalized caption.
/// Returns `None` if the normalized caption is shorter than `MIN_CAPTION_FINGERPRINT_CHARS`.
pub fn compute_caption_fingerprint(source_author: Option<&str>, caption: &str) -> Option<String> {
    let normalized_caption = normalize_caption(caption);
    if normalized_caption.chars().count() < MIN_CAPTION_FINGERPRINT_CHARS {
        return None;
    }

    let normalized_author = source_author
        .map(|a| a.trim().trim_start_matches('@').to_ascii_lowercase())
        .unwrap_or_default();

    let mut hasher = Sha256::new();
    hasher.update(b"caption-v1\0");
    hasher.update(normalized_author.as_bytes());
    hasher.update(b"\0");
    hasher.update(normalized_caption.as_bytes());
    Some(format!("caption:{}", hex::encode(hasher.finalize())))
}

/// Computes a SHA-256 fallback fingerprint from decoded image bytes.
pub fn compute_image_fingerprint(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(b"image-v1\0");
    hasher.update(bytes);
    Some(format!("image:{}", hex::encode(hasher.finalize())))
}

fn clean_non_empty(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}
