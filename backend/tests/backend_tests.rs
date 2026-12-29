use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use chrono::Utc;
use hmac::{Hmac, Mac};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sha2::Sha256;
use tokio::sync::Notify;
use tower::ServiceExt;
use uuid::Uuid;

use magician_backend::api::{build_router, AppState};
use magician_backend::auth::{
    issue_session_token, sign_session_token_with_nonce, verify_bearer_credentials,
    verify_session_token, SESSION_TTL_SECS,
};
use magician_backend::config::AppConfig;
use magician_backend::domain::{
    validate_cover_image, ExtractedRecipe, Ingredient, Recipe, RecipeFilter, RecipePatch,
    RecipeStatus, RecipeStep, MAX_COVER_IMAGE_LEN,
};
use magician_backend::gemini::{
    is_blocked_ip, parse_and_validate_gemini_response, sanitize_cover_timestamp_seconds,
    validate_media_url, AiError, GeminiClient, MediaEnrichmentRequest, MediaFetcher,
    RecipeAiClient, TemporaryMedia, TextExtractionRequest,
};
use magician_backend::instagram::{
    build_instagram_embed_url, is_direct_media_url, is_instagram_https_permalink,
    is_instagram_permalink, parse_webhook_payload, verify_signature, verify_webhook_token,
    InstagramMessenger, MediaKind, ParsedInstagramEvent, SignatureError,
};
use magician_backend::pipeline::{
    DispatchError, InProcessDispatcher, JobDispatcher, PipelineJob, RecipePipeline,
};
use magician_backend::rate_limit::{extract_client_ip, SlidingWindowLimiter};
use magician_backend::repository::{InMemoryRecipeRepository, RecipeRepository, RepoError};
use magician_backend::thumbnail::{
    build_seek_candidates, decode_html_entities, encode_safe_image_data_url,
    extract_embed_poster_url, extract_embed_video_url, extract_og_image_url,
    is_allowed_embed_poster_url, is_allowed_embed_video_url, is_allowed_og_image_url,
    EmbedVideoResolver, FfmpegThumbnailExtractor, HttpEmbedVideoResolver, HttpOgImageFetcher,
    NoopEmbedVideoResolver, NoopOgImageFetcher, NoopThumbnailExtractor, OgImageFetcher,
    ResolvedEmbedMedia, ThumbnailExtractor, EMBED_USER_AGENT,
};

type HmacSha256 = Hmac<Sha256>;

fn sign_body(secret: &str, body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    let sig = mac.finalize().into_bytes();
    format!("sha256={}", hex::encode(sig))
}

async fn read_json(resp: axum::response::Response) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

async fn read_text(resp: axum::response::Response) -> String {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[derive(Default)]
struct RecordingDispatcher {
    jobs: Mutex<Vec<PipelineJob>>,
}

#[async_trait]
impl JobDispatcher for RecordingDispatcher {
    async fn dispatch(&self, job: PipelineJob) -> Result<(), DispatchError> {
        self.jobs.lock().unwrap().push(job);
        Ok(())
    }
}

struct MockAiClient {
    stage1: Mutex<Option<Result<ExtractedRecipe, String>>>,
    stage2: Mutex<Option<Result<ExtractedRecipe, String>>>,
    stage1_gate: Option<Arc<Notify>>,
    stage1_started: Option<Arc<Notify>>,
    stage2_gate: Option<Arc<Notify>>,
    stage2_started: Option<Arc<Notify>>,
    seen_media_len: Mutex<Option<usize>>,
}

impl MockAiClient {
    fn new(
        stage1: Option<Result<ExtractedRecipe, String>>,
        stage2: Option<Result<ExtractedRecipe, String>>,
    ) -> Self {
        Self {
            stage1: Mutex::new(stage1),
            stage2: Mutex::new(stage2),
            stage1_gate: None,
            stage1_started: None,
            stage2_gate: None,
            stage2_started: None,
            seen_media_len: Mutex::new(None),
        }
    }

    fn with_stage1_barrier(
        stage1: Result<ExtractedRecipe, String>,
        stage2: Result<ExtractedRecipe, String>,
        started: Arc<Notify>,
        gate: Arc<Notify>,
    ) -> Self {
        Self {
            stage1: Mutex::new(Some(stage1)),
            stage2: Mutex::new(Some(stage2)),
            stage1_gate: Some(gate),
            stage1_started: Some(started),
            stage2_gate: None,
            stage2_started: None,
            seen_media_len: Mutex::new(None),
        }
    }

    fn with_stage2_barrier(
        stage1: Result<ExtractedRecipe, String>,
        stage2: Result<ExtractedRecipe, String>,
        started: Arc<Notify>,
        gate: Arc<Notify>,
    ) -> Self {
        Self {
            stage1: Mutex::new(Some(stage1)),
            stage2: Mutex::new(Some(stage2)),
            stage1_gate: None,
            stage1_started: None,
            stage2_gate: Some(gate),
            stage2_started: Some(started),
            seen_media_len: Mutex::new(None),
        }
    }
}

#[async_trait]
impl RecipeAiClient for MockAiClient {
    async fn extract_from_text(
        &self,
        _input: &TextExtractionRequest,
    ) -> Result<ExtractedRecipe, AiError> {
        if let Some(started) = &self.stage1_started {
            started.notify_one();
        }
        if let Some(gate) = &self.stage1_gate {
            gate.notified().await;
        }
        let res = self.stage1.lock().unwrap().clone().unwrap();
        res.map_err(AiError::Http)
    }

    async fn enrich_with_media(
        &self,
        input: &MediaEnrichmentRequest,
    ) -> Result<ExtractedRecipe, AiError> {
        *self.seen_media_len.lock().unwrap() = Some(input.media.bytes.len());
        if let Some(started) = &self.stage2_started {
            started.notify_one();
        }
        if let Some(gate) = &self.stage2_gate {
            gate.notified().await;
        }
        let res = self.stage2.lock().unwrap().clone().unwrap();
        res.map_err(AiError::Http)
    }
}

struct MockMediaFetcher {
    result: Mutex<Result<TemporaryMedia, String>>,
    fetched_urls: Mutex<Vec<String>>,
}

impl MockMediaFetcher {
    fn ok(bytes: Vec<u8>, mime_type: &str) -> Self {
        Self {
            result: Mutex::new(Ok(TemporaryMedia {
                bytes,
                mime_type: mime_type.to_string(),
            })),
            fetched_urls: Mutex::new(Vec::new()),
        }
    }

    fn err(msg: &str) -> Self {
        Self {
            result: Mutex::new(Err(msg.to_string())),
            fetched_urls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl MediaFetcher for MockMediaFetcher {
    async fn fetch_temporary(&self, url: &str) -> Result<TemporaryMedia, AiError> {
        self.fetched_urls.lock().unwrap().push(url.to_string());
        match self.result.lock().unwrap().clone() {
            Ok(media) => Ok(media),
            Err(e) => Err(AiError::MediaFetch(e)),
        }
    }
}

#[derive(Default)]
struct RecordingMessenger {
    replies: Mutex<Vec<(String, String, String)>>,
    duplicate_replies: Mutex<Vec<(String, String, String)>>,
    fail_duplicate: bool,
}

#[async_trait]
impl InstagramMessenger for RecordingMessenger {
    async fn send_recipe_reply(
        &self,
        recipient_id: &str,
        title: &str,
        recipe_url: &str,
    ) -> Result<(), String> {
        self.replies.lock().unwrap().push((
            recipient_id.to_string(),
            title.to_string(),
            recipe_url.to_string(),
        ));
        Ok(())
    }

    async fn send_duplicate_recipe_reply(
        &self,
        recipient_id: &str,
        title: &str,
        recipe_url: &str,
    ) -> Result<(), String> {
        self.duplicate_replies.lock().unwrap().push((
            recipient_id.to_string(),
            title.to_string(),
            recipe_url.to_string(),
        ));
        if self.fail_duplicate {
            Err("simulated Graph API error".to_string())
        } else {
            Ok(())
        }
    }
}

/// Wrapper repo that records every status transition for deterministic verification.
struct StatusTrackingRepo {
    inner: Arc<InMemoryRecipeRepository>,
    transitions: Mutex<Vec<RecipeStatus>>,
}

impl StatusTrackingRepo {
    fn new(inner: Arc<InMemoryRecipeRepository>) -> Self {
        Self {
            inner,
            transitions: Mutex::new(Vec::new()),
        }
    }

    fn transitions(&self) -> Vec<RecipeStatus> {
        self.transitions.lock().unwrap().clone()
    }
}

#[async_trait]
impl RecipeRepository for StatusTrackingRepo {
    async fn create(&self, recipe: Recipe) -> Result<Recipe, RepoError> {
        self.transitions.lock().unwrap().push(recipe.status);
        self.inner.create(recipe).await
    }

    async fn get(&self, owner_id: &str, id: Uuid) -> Result<Option<Recipe>, RepoError> {
        self.inner.get(owner_id, id).await
    }

    async fn find_by_source_message_id(
        &self,
        owner_id: &str,
        mid: &str,
    ) -> Result<Option<Uuid>, RepoError> {
        self.inner.find_by_source_message_id(owner_id, mid).await
    }

    async fn find_active_duplicate(
        &self,
        owner_id: &str,
        keys: &magician_backend::dedup::SourceDedupKeys,
    ) -> Result<Option<Recipe>, RepoError> {
        self.inner.find_active_duplicate(owner_id, keys).await
    }

    async fn list(&self, owner_id: &str, filter: &RecipeFilter) -> Result<Vec<Recipe>, RepoError> {
        self.inner.list(owner_id, filter).await
    }

    async fn update_extraction(
        &self,
        owner_id: &str,
        id: Uuid,
        extracted: ExtractedRecipe,
        cover_image: Option<String>,
        status: RecipeStatus,
    ) -> Result<Option<Recipe>, RepoError> {
        self.transitions.lock().unwrap().push(status);
        self.inner
            .update_extraction(owner_id, id, extracted, cover_image, status)
            .await
    }

    async fn mark_failed(
        &self,
        owner_id: &str,
        id: Uuid,
        error_message: String,
    ) -> Result<Option<Recipe>, RepoError> {
        self.transitions.lock().unwrap().push(RecipeStatus::Failed);
        self.inner.mark_failed(owner_id, id, error_message).await
    }

    async fn mark_status(
        &self,
        owner_id: &str,
        id: Uuid,
        status: RecipeStatus,
    ) -> Result<Option<Recipe>, RepoError> {
        self.transitions.lock().unwrap().push(status);
        self.inner.mark_status(owner_id, id, status).await
    }

    async fn patch(
        &self,
        owner_id: &str,
        id: Uuid,
        patch: RecipePatch,
    ) -> Result<Option<Recipe>, RepoError> {
        self.inner.patch(owner_id, id, patch).await
    }

    async fn delete(&self, owner_id: &str, id: Uuid) -> Result<bool, RepoError> {
        self.inner.delete(owner_id, id).await
    }
}

fn sample_extracted(title: &str, generated: bool) -> ExtractedRecipe {
    ExtractedRecipe {
        title: title.to_string(),
        summary: "フライパンひとつで簡単に作れる定番レシピ".to_string(),
        servings: 2.0,
        cook_time_minutes: Some(15),
        tags: vec!["時短".to_string(), "パスタ".to_string()],
        ingredients: vec![
            Ingredient {
                name: "スパゲッティ".to_string(),
                amount: Some(200.0),
                unit: "g".to_string(),
                note: None,
                group: None,
            },
            Ingredient {
                name: "にんにく".to_string(),
                amount: Some(1.0),
                unit: "片".to_string(),
                note: Some("みじん切り".to_string()),
                group: None,
            },
        ],
        steps: vec![
            RecipeStep {
                order: 1,
                instruction: "にんにくを弱火で香り立つまで炒める。".to_string(),
                tip: Some("焦がさないように注意".to_string()),
            },
            RecipeStep {
                order: 2,
                instruction: "茹でたパスタを加えて手早く乳化させる。".to_string(),
                tip: None,
            },
        ],
        is_generated_recipe: generated,
        cover_timestamp_seconds: None,
    }
}

// ---------------------------------------------------------------------------
// 1. HMAC-SHA256 signature & verify token tests
// ---------------------------------------------------------------------------

#[test]
fn hmac_signature_verification_cases() {
    let secret = "super-secret-app-key";
    let body = br#"{"object":"instagram","entry":[]}"#;
    let valid_sig = sign_body(secret, body);

    assert_eq!(verify_signature(secret, body, Some(&valid_sig)), Ok(()));

    // Tampered body must fail.
    let tampered = br#"{"object":"instagram","entry":[1]}"#;
    assert_eq!(
        verify_signature(secret, tampered, Some(&valid_sig)),
        Err(SignatureError::Mismatch)
    );

    // Missing header must fail.
    assert_eq!(
        verify_signature(secret, body, None),
        Err(SignatureError::MissingHeader)
    );

    // Wrong prefix must fail.
    let wrong_prefix = valid_sig.replacen("sha256=", "sha1=", 1);
    assert_eq!(
        verify_signature(secret, body, Some(&wrong_prefix)),
        Err(SignatureError::InvalidFormat)
    );

    // Malformed / short hex must fail.
    assert_eq!(
        verify_signature(secret, body, Some("sha256=not-hex")),
        Err(SignatureError::InvalidFormat)
    );
    assert_eq!(
        verify_signature(secret, body, Some("sha256=abcd")),
        Err(SignatureError::InvalidFormat)
    );

    // Empty secret must fail even with a well-formed signature.
    assert_eq!(
        verify_signature("", body, Some(&valid_sig)),
        Err(SignatureError::EmptySecret)
    );
}

#[test]
fn webhook_token_constant_time_check() {
    assert!(verify_webhook_token("my-verify-token", "my-verify-token"));
    assert!(!verify_webhook_token("my-verify-token", "wrong-token"));
    assert!(!verify_webhook_token("my-verify-token", "my-verify-token2"));
    assert!(!verify_webhook_token("", ""));
    assert!(!verify_webhook_token("", "anything"));
}

// ---------------------------------------------------------------------------
// 2. Instagram Webhook payload parsing tests
// ---------------------------------------------------------------------------

#[test]
fn parse_instagram_webhook_all_message_variants() {
    let payload = json!({
        "object": "instagram",
        "entry": [{
            "id": "page_1",
            "messaging": [
                {
                    "sender": { "id": "user_echo" },
                    "message": { "mid": "m_echo", "text": "Bot reply", "is_echo": true }
                },
                {
                    "sender": { "id": "user_unsupported" },
                    "message": { "mid": "m_unsup", "is_unsupported": true }
                },
                {
                    "sender": { "id": "user_share" },
                    "message": {
                        "mid": "m_share",
                        "text": "これ作りたい",
                        "attachments": [{
                            "type": "share",
                            "payload": {
                                "url": "https://www.instagram.com/p/SHARE123/",
                                "title": "10分トマトパスタ",
                                "username": "chef_taro"
                            }
                        }]
                    }
                },
                {
                    "sender": { "id": "user_post" },
                    "message": {
                        "mid": "m_post",
                        "attachments": [{
                            "type": "ig_post",
                            "payload": {
                                "url": "https://www.instagram.com/p/POST456/",
                                "title": "豚の角煮レシピ",
                                "ig_post_media_id": "17900001"
                            }
                        }]
                    }
                },
                {
                    "sender": { "id": "user_reel" },
                    "message": {
                        "mid": "m_reel",
                        "attachments": [{
                            "type": "ig_reel",
                            "payload": {
                                "url": "https://lookaside.fbsbx.com/ig_messaging_cdn/?asset_id=999",
                                "permalink": "https://www.instagram.com/reel/REEL789/",
                                "title": "絶品キーマカレー",
                                "reel_video_id": "999888"
                            }
                        }]
                    }
                },
                {
                    "sender": { "id": "user_video" },
                    "message": {
                        "mid": "m_video",
                        "attachments": [{
                            "type": "video",
                            "payload": {
                                "url": "https://scontent.cdninstagram.com/v/clip.mp4"
                            }
                        }]
                    }
                },
                {
                    "sender": { "id": "user_image" },
                    "message": {
                        "mid": "m_image",
                        "text": "冷蔵庫のメモ写真",
                        "attachments": [{
                            "type": "image",
                            "payload": {
                                "url": "https://scontent.cdninstagram.com/v/dish.jpg"
                            }
                        }]
                    }
                },
                {
                    "sender": { "id": "user_text" },
                    "message": {
                        "mid": "m_text",
                        "text": "親子丼 鶏もも200g 卵2個 https://www.instagram.com/reel/TEXT111/"
                    }
                }
            ]
        }]
    });

    let bytes = serde_json::to_vec(&payload).unwrap();
    let events = parse_webhook_payload(&bytes).unwrap();
    assert_eq!(events.len(), 7);

    // 1. Unsupported handled gracefully (echo was skipped).
    assert_eq!(
        events[0],
        ParsedInstagramEvent::Unsupported {
            sender_id: "user_unsupported".to_string(),
            mid: Some("m_unsup".to_string()),
        }
    );

    // 2. Share attachment.
    match &events[1] {
        ParsedInstagramEvent::Message(ev) => {
            assert_eq!(ev.sender_id, "user_share");
            assert_eq!(ev.mid.as_deref(), Some("m_share"));
            assert_eq!(
                ev.caption.as_deref(),
                Some("これ作りたい\n10分トマトパスタ")
            );
            assert_eq!(
                ev.source_url.as_deref(),
                Some("https://www.instagram.com/p/SHARE123/")
            );
            assert_eq!(ev.media_url, None);
            assert_eq!(ev.source_author.as_deref(), Some("chef_taro"));
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // 3. ig_post attachment.
    match &events[2] {
        ParsedInstagramEvent::Message(ev) => {
            assert_eq!(ev.sender_id, "user_post");
            assert_eq!(
                ev.source_url.as_deref(),
                Some("https://www.instagram.com/p/POST456/")
            );
            assert_eq!(ev.caption.as_deref(), Some("豚の角煮レシピ"));
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // 4. ig_reel attachment with CDN URL + permalink.
    match &events[3] {
        ParsedInstagramEvent::Message(ev) => {
            assert_eq!(ev.sender_id, "user_reel");
            assert_eq!(ev.media_kind, MediaKind::Video);
            assert_eq!(
                ev.media_url.as_deref(),
                Some("https://lookaside.fbsbx.com/ig_messaging_cdn/?asset_id=999")
            );
            assert_eq!(
                ev.source_url.as_deref(),
                Some("https://www.instagram.com/reel/REEL789/")
            );
            assert_eq!(ev.caption.as_deref(), Some("絶品キーマカレー"));
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // 5. video attachment.
    match &events[4] {
        ParsedInstagramEvent::Message(ev) => {
            assert_eq!(ev.sender_id, "user_video");
            assert_eq!(ev.media_kind, MediaKind::Video);
            assert_eq!(
                ev.media_url.as_deref(),
                Some("https://scontent.cdninstagram.com/v/clip.mp4")
            );
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // 6. image attachment.
    match &events[5] {
        ParsedInstagramEvent::Message(ev) => {
            assert_eq!(ev.sender_id, "user_image");
            assert_eq!(ev.media_kind, MediaKind::Image);
            assert_eq!(
                ev.media_url.as_deref(),
                Some("https://scontent.cdninstagram.com/v/dish.jpg")
            );
            assert_eq!(ev.caption.as_deref(), Some("冷蔵庫のメモ写真"));
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // 7. plain text with URL extraction.
    match &events[6] {
        ParsedInstagramEvent::Message(ev) => {
            assert_eq!(ev.sender_id, "user_text");
            assert_eq!(
                ev.source_url.as_deref(),
                Some("https://www.instagram.com/reel/TEXT111/")
            );
            assert_eq!(ev.media_kind, MediaKind::Unknown);
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 3. Gemini JSON response parsing & validation tests
// ---------------------------------------------------------------------------

#[test]
fn gemini_response_parsing_and_normalization() {
    let raw = r#"{
        "title": "  ガーリックシュリンプ  ",
        "summary": " プリプリ食感のハワイ風おかず ",
        "servings": 0,
        "cook_time_minutes": 12,
        "tags": [" 海老 ", "時短", "海老", ""],
        "ingredients": [
            {"name": "  むきえび ", "amount": 200, "unit": " g ", "note": " 背わたを取る "},
            {"name": "   ", "amount": 1, "unit": "個"},
            {"name": "塩", "amount": null, "unit": "少々"}
        ],
        "steps": [
            {"order": 10, "instruction": " えびの水気を拭く "},
            {"order": 99, "instruction": "   "},
            {"order": 5, "instruction": " にんにくとバターで炒める ", "tip": " 強火で手早く "}
        ],
        "is_generated_recipe": false
    }"#;

    let parsed = parse_and_validate_gemini_response(raw).unwrap();
    assert_eq!(parsed.title, "ガーリックシュリンプ");
    assert_eq!(parsed.summary, "プリプリ食感のハワイ風おかず");
    assert_eq!(parsed.servings, 2.0); // normalized from 0
    assert_eq!(parsed.cook_time_minutes, Some(12));
    assert_eq!(parsed.tags, vec!["海老", "時短"]);
    assert_eq!(parsed.ingredients.len(), 2);
    assert_eq!(parsed.ingredients[0].name, "むきえび");
    assert_eq!(parsed.ingredients[0].unit, "g");
    assert_eq!(parsed.ingredients[0].note.as_deref(), Some("背わたを取る"));
    assert_eq!(parsed.ingredients[1].amount, None);
    assert_eq!(parsed.steps.len(), 2);
    assert_eq!(parsed.steps[0].order, 1);
    assert_eq!(parsed.steps[1].order, 2);
    assert_eq!(parsed.steps[1].tip.as_deref(), Some("強火で手早く"));
    assert!(!parsed.is_generated_recipe);

    // Markdown fenced JSON with is_generated_recipe = true.
    let fenced = "```json\n{\"title\":\"特製オムライス\",\"summary\":\"再現レシピ\",\"servings\":1.5,\"tags\":[\"洋食\"],\"ingredients\":[{\"name\":\"卵\",\"amount\":3,\"unit\":\"個\"}],\"steps\":[{\"order\":3,\"instruction\":\"半熟に焼く\"}],\"is_generated_recipe\":true}\n```";
    let parsed_fenced = parse_and_validate_gemini_response(fenced).unwrap();
    assert_eq!(parsed_fenced.title, "特製オムライス");
    assert_eq!(parsed_fenced.servings, 1.5);
    assert!(parsed_fenced.is_generated_recipe);
    assert_eq!(parsed_fenced.steps[0].order, 1);

    // Empty title must fail.
    let empty_title = r#"{"title":"   ","summary":"","servings":2,"tags":[],"ingredients":[],"steps":[],"is_generated_recipe":false}"#;
    assert!(parse_and_validate_gemini_response(empty_title).is_err());

    // Invalid JSON must fail.
    assert!(parse_and_validate_gemini_response("not json").is_err());
}

#[tokio::test]
async fn ssrf_guard_blocks_unsafe_urls_and_ips() {
    assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))));
    assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
    assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
    assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
    assert!(is_blocked_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
    assert!(is_blocked_ip(IpAddr::V6(
        "::ffff:127.0.0.1".parse().unwrap()
    )));
    assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))));

    assert!(validate_media_url("http://example.com/a.mp4")
        .await
        .is_err());
    assert!(validate_media_url("https://localhost/a.mp4").await.is_err());
    assert!(validate_media_url("https://127.0.0.1/a.mp4").await.is_err());
    assert!(
        validate_media_url("https://169.254.169.254/latest/meta-data/")
            .await
            .is_err()
    );
    assert!(validate_media_url("https://[::1]/a.mp4").await.is_err());
    assert!(validate_media_url("https://user:pass@93.184.216.34/a.mp4")
        .await
        .is_err());
    assert!(validate_media_url("https://93.184.216.34/video.mp4")
        .await
        .is_ok());
}

// ---------------------------------------------------------------------------
// 4. HTTP API routing, owner isolation, sync, search, ingest, webhook tests
// ---------------------------------------------------------------------------

fn make_test_app() -> (
    axum::Router,
    Arc<InMemoryRecipeRepository>,
    Arc<RecordingDispatcher>,
) {
    let (app, repo, dispatcher, _) =
        make_test_app_with_messenger(Arc::new(RecordingMessenger::default()));
    (app, repo, dispatcher)
}

fn make_test_app_with_messenger(
    messenger: Arc<RecordingMessenger>,
) -> (
    axum::Router,
    Arc<InMemoryRecipeRepository>,
    Arc<RecordingDispatcher>,
    Arc<RecordingMessenger>,
) {
    let repo = Arc::new(InMemoryRecipeRepository::new());
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let config = Arc::new(AppConfig {
        instagram_app_secret: Some("test-app-secret".to_string()),
        instagram_verify_token: Some("test-verify-token".to_string()),
        default_owner_id: "default".to_string(),
        ..AppConfig::default()
    });
    let app = build_router(AppState {
        repo: repo.clone(),
        dispatcher: dispatcher.clone(),
        messenger: messenger.clone(),
        config,
    });
    (app, repo, dispatcher, messenger)
}

#[tokio::test]
async fn healthz_and_webhook_get_challenge() {
    let (app, _, _) = make_test_app();

    // /healthz
    let resp = app
        .clone()
        .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(read_json(resp).await, json!({ "status": "ok" }));

    // Valid webhook verification challenge.
    let resp = app
        .clone()
        .oneshot(
            Request::get(
                "/api/webhook/instagram?hub.mode=subscribe&hub.verify_token=test-verify-token&hub.challenge=challenge_999",
            )
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(read_text(resp).await, "challenge_999");

    // Wrong verify token -> 403.
    let resp = app
        .clone()
        .oneshot(
            Request::get(
                "/api/webhook/instagram?hub.mode=subscribe&hub.verify_token=wrong&hub.challenge=abc",
            )
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Wrong hub.mode -> 403.
    let resp = app
        .oneshot(
            Request::get(
                "/api/webhook/instagram?hub.mode=unsubscribe&hub.verify_token=test-verify-token&hub.challenge=abc",
            )
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn webhook_post_signature_and_queuing() {
    let (app, repo, dispatcher) = make_test_app();

    let payload = json!({
        "object": "instagram",
        "entry": [{
            "messaging": [
                {
                    "sender": { "id": "ig_sender_42" },
                    "message": { "mid": "m1", "is_unsupported": true }
                },
                {
                    "sender": { "id": "ig_sender_42" },
                    "message": {
                        "mid": "m2",
                        "attachments": [{
                            "type": "ig_reel",
                            "payload": {
                                "url": "https://lookaside.fbsbx.com/ig_messaging_cdn/reel.mp4",
                                "permalink": "https://www.instagram.com/reel/ABC/",
                                "title": "ワンパンペペロンチーノ"
                            }
                        }]
                    }
                }
            ]
        }]
    });
    let raw_bytes = serde_json::to_vec(&payload).unwrap();

    // Invalid signature -> 401.
    let resp = app
        .clone()
        .oneshot(
            Request::post("/api/webhook/instagram")
                .header("content-type", "application/json")
                .header(
                    "x-hub-signature-256",
                    "sha256=0000000000000000000000000000000000000000000000000000000000000000",
                )
                .body(Body::from(raw_bytes.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Valid signature -> 200 with queued=1 (unsupported skipped cleanly).
    let sig = sign_body("test-app-secret", &raw_bytes);
    let resp = app
        .oneshot(
            Request::post("/api/webhook/instagram")
                .header("content-type", "application/json")
                .header("x-hub-signature-256", sig)
                .body(Body::from(raw_bytes))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        read_json(resp).await,
        json!({ "status": "accepted", "queued": 1 })
    );

    let recipe_id = {
        let jobs = dispatcher.jobs.lock().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            jobs[0].reply_to_instagram_sender.as_deref(),
            Some("ig_sender_42")
        );
        jobs[0].recipe_id
    };
    let stored = repo.get("default", recipe_id).await.unwrap().unwrap();
    assert_eq!(stored.status, RecipeStatus::Processing);
    assert_eq!(
        stored.source_url.as_deref(),
        Some("https://www.instagram.com/reel/ABC/")
    );
}

#[tokio::test]
async fn owner_isolation_filtering_sync_patch_delete_and_ingest() {
    let (app, repo, dispatcher) = make_test_app();

    // Seed recipes for two distinct owners.
    let mut r_alice_1 = Recipe::new_processing("alice", "鶏の唐揚げ", None, None);
    r_alice_1.summary = "サクサク醤油味".to_string();
    r_alice_1.tags = vec!["和食".to_string(), "揚げ物".to_string()];
    r_alice_1.ingredients = vec![Ingredient {
        name: "鶏もも肉".to_string(),
        amount: Some(300.0),
        unit: "g".to_string(),
        note: None,
        group: None,
    }];
    r_alice_1.is_favorite = true;
    r_alice_1.status = RecipeStatus::Ready;
    let r_alice_1 = repo.create(r_alice_1).await.unwrap();

    tokio::time::sleep(Duration::from_millis(2)).await;
    let t_midpoint = Utc::now();
    tokio::time::sleep(Duration::from_millis(5)).await;

    let mut r_alice_2 = Recipe::new_processing("alice", "Creamy Carbonara", None, None);
    r_alice_2.summary = "Egg and bacon pasta".to_string();
    r_alice_2.tags = vec!["イタリアン".to_string()];
    r_alice_2.ingredients = vec![Ingredient {
        name: "Parmesan Cheese".to_string(),
        amount: Some(40.0),
        unit: "g".to_string(),
        note: None,
        group: None,
    }];
    r_alice_2.status = RecipeStatus::Ready;
    let r_alice_2 = repo.create(r_alice_2).await.unwrap();

    let r_bob = repo
        .create(Recipe::new_processing(
            "bob",
            "ボブの秘密カレー",
            None,
            None,
        ))
        .await
        .unwrap();

    // 1. List with owner isolation: alice sees only her 2 recipes.
    let resp = app
        .clone()
        .oneshot(
            Request::get("/api/recipes")
                .header("x-owner-id", "alice")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = read_json(resp).await;
    assert!(body["server_time"].is_string());
    let recipes = body["recipes"].as_array().unwrap();
    assert_eq!(recipes.len(), 2);
    assert_eq!(recipes[0]["id"], r_alice_2.id.to_string()); // newest updated_at first
    assert_eq!(recipes[1]["id"], r_alice_1.id.to_string());

    // 2. Differential sync via updated_since.
    let since_param = url::form_urlencoded::byte_serialize(t_midpoint.to_rfc3339().as_bytes())
        .collect::<String>();
    let resp = app
        .clone()
        .oneshot(
            Request::get(format!("/api/recipes?updated_since={since_param}"))
                .header("x-owner-id", "alice")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let diff = read_json(resp).await;
    assert_eq!(diff["recipes"].as_array().unwrap().len(), 1);
    assert_eq!(diff["recipes"][0]["id"], r_alice_2.id.to_string());

    // 3. Search `q` case-insensitively across ingredient name.
    let resp = app
        .clone()
        .oneshot(
            Request::get("/api/recipes?q=parmesan")
                .header("x-owner-id", "alice")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let q_res = read_json(resp).await;
    assert_eq!(q_res["recipes"].as_array().unwrap().len(), 1);
    assert_eq!(q_res["recipes"][0]["id"], r_alice_2.id.to_string());

    // 4. Filter by tag & favorite.
    let tag_encoded = url::form_urlencoded::byte_serialize("和食".as_bytes()).collect::<String>();
    let resp = app
        .clone()
        .oneshot(
            Request::get(format!("/api/recipes?tag={tag_encoded}&favorite=true"))
                .header("x-owner-id", "alice")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let tag_res = read_json(resp).await;
    assert_eq!(tag_res["recipes"].as_array().unwrap().len(), 1);
    assert_eq!(tag_res["recipes"][0]["id"], r_alice_1.id.to_string());

    // 5. Cross-owner GET / PATCH / DELETE must return 404.
    let resp = app
        .clone()
        .oneshot(
            Request::get(format!("/api/recipes/{}", r_bob.id))
                .header("x-owner-id", "alice")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let resp = app
        .clone()
        .oneshot(
            Request::patch(format!("/api/recipes/{}", r_bob.id))
                .header("x-owner-id", "alice")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"title":"乗っ取り"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let resp = app
        .clone()
        .oneshot(
            Request::delete(format!("/api/recipes/{}", r_bob.id))
                .header("x-owner-id", "alice")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert!(repo.get("bob", r_bob.id).await.unwrap().is_some());

    // 6. PATCH validation: servings <= 0 and empty title -> 400.
    let resp = app
        .clone()
        .oneshot(
            Request::patch(format!("/api/recipes/{}", r_alice_1.id))
                .header("x-owner-id", "alice")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"servings":0}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let resp = app
        .clone()
        .oneshot(
            Request::patch(format!("/api/recipes/{}", r_alice_1.id))
                .header("x-owner-id", "alice")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"title":"   "}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Valid PATCH updates fields & clears cook_time_minutes when null.
    let resp = app
        .clone()
        .oneshot(
            Request::patch(format!("/api/recipes/{}", r_alice_1.id))
                .header("x-owner-id", "alice")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"title":"極上唐揚げ","servings":4,"cook_time_minutes":20,"memo":"次は生姜多め"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let patched = read_json(resp).await;
    assert_eq!(patched["title"], "極上唐揚げ");
    assert_eq!(patched["servings"], 4.0);
    assert_eq!(patched["cook_time_minutes"], 20);
    assert_eq!(patched["memo"], "次は生姜多め");

    // 7. POST /api/recipes/ingest validation & base64 decode.
    let resp = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("x-owner-id", "alice")
                .header("content-type", "application/json")
                .body(Body::from(r#"{}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let resp = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("x-owner-id", "alice")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"image_base64":"!!!not-base64!!!"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let img_b64 = BASE64_STANDARD.encode(b"\x89PNGfakeimage");
    let ingest_body = json!({
        "caption": "バナナパンケーキ",
        "image_base64": format!("data:image/png;base64,{img_b64}"),
        "source_author": "alice_kitchen"
    });
    let resp = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("x-owner-id", "alice")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&ingest_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let created = read_json(resp).await;
    assert_eq!(created["status"], "processing");
    assert_eq!(created["owner_id"], "alice");
    assert_eq!(created["title"], "バナナパンケーキ");

    {
        let jobs = dispatcher.jobs.lock().unwrap();
        assert_eq!(jobs.len(), 1);
        let media = jobs[0].inline_media.as_ref().unwrap();
        assert_eq!(media.mime_type, "image/png");
        assert_eq!(media.bytes, b"\x89PNGfakeimage");
    }

    // 8. DELETE own recipe -> 204, then GET -> 404.
    let resp = app
        .clone()
        .oneshot(
            Request::delete(format!("/api/recipes/{}", r_alice_1.id))
                .header("x-owner-id", "alice")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let resp = app
        .oneshot(
            Request::get(format!("/api/recipes/{}", r_alice_1.id))
                .header("x-owner-id", "alice")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------
// 5. Two-stage async pipeline mock tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pipeline_two_stage_enrichment_and_dm_reply() {
    let mem_repo = Arc::new(InMemoryRecipeRepository::new());
    let repo = Arc::new(StatusTrackingRepo::new(mem_repo));

    let started = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let ai = Arc::new(MockAiClient::with_stage2_barrier(
        Ok(sample_extracted("下書きペペロンチーノ", false)),
        Ok(sample_extracted(
            "完成版ペペロンチーノ（動画解析済み）",
            false,
        )),
        started.clone(),
        gate.clone(),
    ));
    let fetcher = Arc::new(MockMediaFetcher::ok(vec![1, 2, 3, 4, 5], "video/mp4"));
    let messenger = Arc::new(RecordingMessenger::default());

    let pipeline = Arc::new(RecipePipeline::new(
        repo.clone(),
        ai.clone(),
        fetcher.clone(),
        Arc::new(NoopThumbnailExtractor),
        messenger.clone(),
        "https://magician.example.com".to_string(),
    ));

    let recipe = repo
        .create(Recipe::new_processing(
            "default",
            "解析中",
            Some("https://www.instagram.com/reel/XYZ/".to_string()),
            Some("chef_k".to_string()),
        ))
        .await
        .unwrap();

    let job = PipelineJob {
        recipe_id: recipe.id,
        owner_id: "default".to_string(),
        caption: Some("にんにくパスタ".to_string()),
        source_url: Some("https://www.instagram.com/reel/XYZ/".to_string()),
        source_author: Some("chef_k".to_string()),
        media_url: Some("https://lookaside.fbsbx.com/tmp/reel.mp4".to_string()),
        inline_media: None,
        reply_to_instagram_sender: Some("ig_user_77".to_string()),
    };

    let dispatcher = InProcessDispatcher::new(pipeline, 2);
    dispatcher.dispatch(job).await.unwrap();

    // Wait until Stage 2 has started: at this moment Stage 1 must be persisted with `enriching`.
    started.notified().await;
    let mid = repo.get("default", recipe.id).await.unwrap().unwrap();
    assert_eq!(mid.status, RecipeStatus::Enriching);
    assert_eq!(mid.title, "下書きペペロンチーノ");

    // Release Stage 2 and wait for Ready.
    gate.notify_one();
    let final_recipe = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let current = repo.get("default", recipe.id).await.unwrap().unwrap();
            if current.status == RecipeStatus::Ready {
                break current;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("pipeline did not reach Ready in time");

    assert_eq!(final_recipe.title, "完成版ペペロンチーノ（動画解析済み）");
    assert_eq!(
        repo.transitions(),
        vec![
            RecipeStatus::Processing,
            RecipeStatus::Enriching,
            RecipeStatus::Ready
        ]
    );
    assert_eq!(*ai.seen_media_len.lock().unwrap(), Some(5));
    assert_eq!(
        *fetcher.fetched_urls.lock().unwrap(),
        vec!["https://lookaside.fbsbx.com/tmp/reel.mp4".to_string()]
    );

    // Ensure persisted Recipe JSON contains no media bytes or temporary CDN URLs.
    let serialized = serde_json::to_string(&final_recipe).unwrap();
    assert!(!serialized.contains("lookaside.fbsbx.com"));

    // Verify Instagram DM reply callback.
    let replies = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let r = messenger.replies.lock().unwrap().clone();
            if !r.is_empty() {
                break r;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("DM reply was not sent");

    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].0, "ig_user_77");
    assert_eq!(replies[0].1, "完成版ペペロンチーノ（動画解析済み）");
    assert_eq!(
        replies[0].2,
        format!("https://magician.example.com/#/recipes/{}", recipe.id)
    );
}

#[tokio::test]
async fn pipeline_stage2_failure_preserves_stage1_draft() {
    let repo = Arc::new(InMemoryRecipeRepository::new());
    let ai = Arc::new(MockAiClient::new(
        Some(Ok(sample_extracted("テキスト抽出レシピ", false))),
        Some(Err("Gemini media timeout".to_string())),
    ));
    let fetcher = Arc::new(MockMediaFetcher::err("CDN link expired"));
    let messenger = Arc::new(RecordingMessenger::default());

    let pipeline = RecipePipeline::new(
        repo.clone(),
        ai,
        fetcher,
        Arc::new(NoopThumbnailExtractor),
        messenger.clone(),
        "https://magician.example.com".to_string(),
    );

    let recipe = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();

    pipeline
        .execute(PipelineJob {
            recipe_id: recipe.id,
            owner_id: "default".to_string(),
            caption: Some("材料: パスタ200g".to_string()),
            source_url: None,
            source_author: None,
            media_url: Some("https://cdn.example.com/expired.mp4".to_string()),
            inline_media: None,
            reply_to_instagram_sender: Some("ig_user_88".to_string()),
        })
        .await;

    let final_recipe = repo.get("default", recipe.id).await.unwrap().unwrap();
    assert_eq!(final_recipe.status, RecipeStatus::Ready);
    assert_eq!(final_recipe.title, "テキスト抽出レシピ");
    assert!(final_recipe.error_message.is_none());

    let replies = messenger.replies.lock().unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].0, "ig_user_88");
    assert_eq!(replies[0].1, "テキスト抽出レシピ");
}

#[tokio::test]
async fn pipeline_marks_failed_when_no_stage_succeeds() {
    let repo = Arc::new(InMemoryRecipeRepository::new());
    let ai = Arc::new(MockAiClient::new(
        Some(Err("Stage 1 error".to_string())),
        Some(Err("Stage 2 error".to_string())),
    ));
    let fetcher = Arc::new(MockMediaFetcher::ok(vec![9, 9], "image/jpeg"));
    let messenger = Arc::new(RecordingMessenger::default());

    let pipeline = RecipePipeline::new(
        repo.clone(),
        ai,
        fetcher,
        Arc::new(NoopThumbnailExtractor),
        messenger.clone(),
        "https://magician.example.com".to_string(),
    );

    let recipe = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();

    pipeline
        .execute(PipelineJob {
            recipe_id: recipe.id,
            owner_id: "default".to_string(),
            caption: Some("メモ".to_string()),
            source_url: None,
            source_author: None,
            media_url: Some("https://cdn.example.com/pic.jpg".to_string()),
            inline_media: None,
            reply_to_instagram_sender: Some("ig_user_99".to_string()),
        })
        .await;

    let failed = repo.get("default", recipe.id).await.unwrap().unwrap();
    assert_eq!(failed.status, RecipeStatus::Failed);
    let err_msg = failed.error_message.as_deref().unwrap_or("");
    assert!(
        err_msg.contains("AIによるレシピ解析に失敗しました"),
        "expected safe Japanese failure message, got: {err_msg}"
    );
    assert!(
        !err_msg.contains("Stage 1 error") && !err_msg.contains("Stage 2 error"),
        "raw internal errors must not leak into recipe.error_message: {err_msg}"
    );
    assert!(messenger.replies.lock().unwrap().is_empty());
}

#[tokio::test]
async fn pipeline_text_only_and_stage1_fail_stage2_recover() {
    // 1. Text-only goes Processing -> Ready directly without fetching media.
    let mem_repo = Arc::new(InMemoryRecipeRepository::new());
    let repo = Arc::new(StatusTrackingRepo::new(mem_repo));
    let ai = Arc::new(MockAiClient::new(
        Some(Ok(sample_extracted("テキストのみレシピ", false))),
        None,
    ));
    let fetcher = Arc::new(MockMediaFetcher::err("should not be called"));
    let messenger = Arc::new(RecordingMessenger::default());

    let pipeline = RecipePipeline::new(
        repo.clone(),
        ai,
        fetcher.clone(),
        Arc::new(NoopThumbnailExtractor),
        messenger,
        "https://magician.example.com".to_string(),
    );

    let recipe = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();

    pipeline
        .execute(PipelineJob {
            recipe_id: recipe.id,
            owner_id: "default".to_string(),
            caption: Some("材料: 卵2個、醤油小さじ1".to_string()),
            source_url: None,
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;

    let done = repo.get("default", recipe.id).await.unwrap().unwrap();
    assert_eq!(done.status, RecipeStatus::Ready);
    assert_eq!(done.title, "テキストのみレシピ");
    assert_eq!(
        repo.transitions(),
        vec![RecipeStatus::Processing, RecipeStatus::Ready]
    );
    assert!(fetcher.fetched_urls.lock().unwrap().is_empty());

    // 2. Stage 1 fails, Stage 2 succeeds with inline media -> Ready.
    let repo2 = Arc::new(InMemoryRecipeRepository::new());
    let ai2 = Arc::new(MockAiClient::new(
        Some(Err("Stage 1 transient error".to_string())),
        Some(Ok(sample_extracted("画像から再構成したカレー", true))),
    ));
    let fetcher2 = Arc::new(MockMediaFetcher::err("inline media should bypass fetcher"));
    let messenger2 = Arc::new(RecordingMessenger::default());

    let pipeline2 = RecipePipeline::new(
        repo2.clone(),
        ai2.clone(),
        fetcher2.clone(),
        Arc::new(NoopThumbnailExtractor),
        messenger2,
        "https://magician.example.com".to_string(),
    );

    let recipe2 = repo2
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();

    pipeline2
        .execute(PipelineJob {
            recipe_id: recipe2.id,
            owner_id: "default".to_string(),
            caption: Some("今日の晩ごはん".to_string()),
            source_url: None,
            source_author: None,
            media_url: None,
            inline_media: Some(TemporaryMedia {
                bytes: vec![0xFF, 0xD8, 0xFF],
                mime_type: "image/jpeg".to_string(),
            }),
            reply_to_instagram_sender: None,
        })
        .await;

    let done2 = repo2.get("default", recipe2.id).await.unwrap().unwrap();
    assert_eq!(done2.status, RecipeStatus::Ready);
    assert!(done2.is_generated_recipe);
    assert_eq!(done2.title, "画像から再構成したカレー");
    assert_eq!(*ai2.seen_media_len.lock().unwrap(), Some(3));
    assert!(fetcher2.fetched_urls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn patch_cook_time_null_and_default_owner_fallback() {
    let (app, repo, _) = make_test_app();

    let mut r = Recipe::new_processing("default", "味噌汁", None, None);
    r.cook_time_minutes = Some(10);
    r.status = RecipeStatus::Ready;
    let r = repo.create(r).await.unwrap();

    // Whitespace-only X-Owner-Id falls back to default_owner_id ("default").
    let resp = app
        .clone()
        .oneshot(
            Request::patch(format!("/api/recipes/{}", r.id))
                .header("x-owner-id", "   ")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"memo":"出汁多め"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = read_json(resp).await;
    assert_eq!(v["cook_time_minutes"], 10); // omitted -> preserved
    assert_eq!(v["memo"], "出汁多め");

    // Explicit null clears cook_time_minutes.
    let resp = app
        .oneshot(
            Request::patch(format!("/api/recipes/{}", r.id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"cook_time_minutes":null}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = read_json(resp).await;
    assert!(v["cook_time_minutes"].is_null());
}

#[test]
fn parse_story_mention_and_reel_attachments() {
    let payload = json!({
        "object": "instagram",
        "entry": [{
            "messaging": [
                {
                    "sender": { "id": "u1" },
                    "message": {
                        "mid": "m_story",
                        "attachments": [{
                            "type": "ig_story_mention",
                            "payload": {
                                "url": "https://scontent.cdninstagram.com/v/story.jpg"
                            }
                        }]
                    }
                },
                {
                    "sender": { "id": "u2" },
                    "message": {
                        "mid": "m_reel_short",
                        "attachments": [{
                            "type": "reel",
                            "payload": {
                                "url": "https://www.instagram.com/reel/SHORT99/",
                                "title": "簡単オムレツ"
                            }
                        }]
                    }
                }
            ]
        }]
    });

    let events = parse_webhook_payload(&serde_json::to_vec(&payload).unwrap()).unwrap();
    assert_eq!(events.len(), 2);

    match &events[0] {
        ParsedInstagramEvent::Message(ev) => {
            assert_eq!(ev.media_kind, MediaKind::Image);
            assert_eq!(
                ev.media_url.as_deref(),
                Some("https://scontent.cdninstagram.com/v/story.jpg")
            );
        }
        other => panic!("unexpected event: {other:?}"),
    }

    match &events[1] {
        ParsedInstagramEvent::Message(ev) => {
            assert_eq!(ev.media_kind, MediaKind::Video);
            assert_eq!(
                ev.source_url.as_deref(),
                Some("https://www.instagram.com/reel/SHORT99/")
            );
            assert_eq!(ev.caption.as_deref(), Some("簡単オムレツ"));
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 6. Security hardening, drain, idempotency, bounds, and optional PG tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ssrf_guard_blocks_extended_ipv4_and_ipv6_ranges_and_returns_addrs() {
    // IPv4 0.0.0.0/8 ("this network")
    assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0))));
    assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(0, 1, 2, 3))));
    assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(0, 255, 255, 255))));

    // IPv6 deprecated IPv4-compatible (::/96)
    assert!(is_blocked_ip(IpAddr::V6("::127.0.0.1".parse().unwrap())));
    assert!(is_blocked_ip(IpAddr::V6("::10.0.0.1".parse().unwrap())));
    assert!(is_blocked_ip(IpAddr::V6(
        "::93.184.216.34".parse().unwrap()
    )));

    // IPv6 NAT64 well-known (64:ff9b::/96) and local-use (64:ff9b:1::/48)
    assert!(is_blocked_ip(IpAddr::V6(
        "64:ff9b::127.0.0.1".parse().unwrap()
    )));
    assert!(is_blocked_ip(IpAddr::V6(
        "64:ff9b::93.184.216.34".parse().unwrap()
    )));
    assert!(is_blocked_ip(IpAddr::V6("64:ff9b:1::1".parse().unwrap())));
    assert!(is_blocked_ip(IpAddr::V6(
        "64:ff9b:1:abcd::1".parse().unwrap()
    )));

    // IPv6 6to4 (2002::/16)
    assert!(is_blocked_ip(IpAddr::V6(
        "2002:7f00:0001::1".parse().unwrap()
    )));
    assert!(is_blocked_ip(IpAddr::V6("2002::1".parse().unwrap())));

    // IPv6 Teredo (2001:0000::/32)
    assert!(is_blocked_ip(IpAddr::V6("2001:0000::1".parse().unwrap())));
    assert!(is_blocked_ip(IpAddr::V6(
        "2001:0:4136:e378:8000:63bf:3fff:fdd2".parse().unwrap()
    )));

    // IPv6 deprecated site-local (fec0::/10)
    assert!(is_blocked_ip(IpAddr::V6("fec0::1".parse().unwrap())));
    assert!(is_blocked_ip(IpAddr::V6("feff::1".parse().unwrap())));

    // Public IPv6 remains allowed
    let public_v6: Ipv6Addr = "2606:2800:220:1:248:1893:25c8:1946".parse().unwrap();
    assert!(!is_blocked_ip(IpAddr::V6(public_v6)));

    // validate_media_url rejects newly blocked ranges and returns pinned SocketAddrs for valid public IPs
    assert!(validate_media_url("https://0.1.2.3/a.mp4").await.is_err());
    assert!(validate_media_url("https://[64:ff9b::127.0.0.1]/a.mp4")
        .await
        .is_err());
    assert!(validate_media_url("https://[2002:7f00:1::1]/a.mp4")
        .await
        .is_err());
    assert!(validate_media_url("https://[2001:0::1]/a.mp4")
        .await
        .is_err());
    assert!(validate_media_url("https://[fec0::1]/a.mp4").await.is_err());

    let (parsed_url, addrs) = validate_media_url("https://93.184.216.34:8443/video.mp4")
        .await
        .unwrap();
    assert_eq!(parsed_url.host_str(), Some("93.184.216.34"));
    assert_eq!(
        addrs,
        vec![std::net::SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            8443
        )]
    );

    let (_, v6_addrs) = validate_media_url("https://[2606:2800:220:1:248:1893:25c8:1946]/v.mp4")
        .await
        .unwrap();
    assert_eq!(
        v6_addrs,
        vec![std::net::SocketAddr::new(IpAddr::V6(public_v6), 443)]
    );
}

#[tokio::test]
async fn dispatcher_drain_waits_for_in_flight_jobs_and_reports_timeout() {
    assert_eq!(AppConfig::default().media_max_bytes, 14 * 1024 * 1024);

    let repo = Arc::new(InMemoryRecipeRepository::new());
    let started = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let ai = Arc::new(MockAiClient::with_stage1_barrier(
        Ok(sample_extracted("ドレイン確認レシピ", false)),
        Ok(sample_extracted("unused", false)),
        started.clone(),
        gate.clone(),
    ));
    let fetcher = Arc::new(MockMediaFetcher::err("unused"));
    let messenger = Arc::new(RecordingMessenger::default());
    let pipeline = Arc::new(RecipePipeline::new(
        repo.clone(),
        ai,
        fetcher,
        Arc::new(NoopThumbnailExtractor),
        messenger,
        "https://magician.example.com".to_string(),
    ));

    let recipe = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();

    let dispatcher = InProcessDispatcher::new(pipeline, 2);
    dispatcher
        .dispatch(PipelineJob {
            recipe_id: recipe.id,
            owner_id: "default".to_string(),
            caption: Some("テスト".to_string()),
            source_url: None,
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await
        .unwrap();

    started.notified().await;

    // While blocked on gate, a short drain times out and reports 1 remaining job.
    assert_eq!(dispatcher.drain(Duration::from_millis(30)).await, 1);

    // Release the job and verify drain completes cleanly with 0 remaining.
    gate.notify_one();
    assert_eq!(dispatcher.drain(Duration::from_secs(2)).await, 0);

    let finished = repo.get("default", recipe.id).await.unwrap().unwrap();
    assert_eq!(finished.status, RecipeStatus::Ready);
}

#[test]
fn config_debug_redacts_secrets_and_instagram_owner_id_parsing() {
    let cfg = AppConfig {
        database_url: Some("postgres://user:db_super_secret@localhost/db".to_string()),
        gemini_api_key: Some("AIza-gemini-secret-value".to_string()),
        instagram_app_secret: Some("ig-app-secret-value".to_string()),
        instagram_verify_token: Some("ig-verify-secret-value".to_string()),
        instagram_access_token: Some("ig-access-secret-value".to_string()),
        api_auth_token: Some("api-bearer-secret-value".to_string()),
        ..AppConfig::default()
    };

    let debug_str = format!("{cfg:?}");
    assert!(debug_str.contains("[REDACTED]"));
    for leaked in [
        "db_super_secret",
        "AIza-gemini-secret-value",
        "ig-app-secret-value",
        "ig-verify-secret-value",
        "ig-access-secret-value",
        "api-bearer-secret-value",
    ] {
        assert!(
            !debug_str.contains(leaked),
            "Debug output leaked secret: {leaked}"
        );
    }

    // Unset INSTAGRAM_OWNER_ID inherits DEFAULT_OWNER_ID.
    let mut vars = std::collections::HashMap::new();
    vars.insert("DEFAULT_OWNER_ID", "home-kitchen");
    let cfg_default = AppConfig::from_lookup(|k| {
        vars.get(k)
            .map(|v| (*v).to_string())
            .ok_or(std::env::VarError::NotPresent)
    });
    assert_eq!(cfg_default.default_owner_id, "home-kitchen");
    assert_eq!(
        cfg_default.instagram_owner_id.as_deref(),
        Some("home-kitchen")
    );
    assert_eq!(cfg_default.api_auth_token, None);

    // Explicitly empty/whitespace INSTAGRAM_OWNER_ID disables shared owner (per-sender ig:<sender_id>).
    vars.insert("INSTAGRAM_OWNER_ID", "   ");
    vars.insert("API_AUTH_TOKEN", "  secret-api-token  ");
    let cfg_isolated = AppConfig::from_lookup(|k| {
        vars.get(k)
            .map(|v| (*v).to_string())
            .ok_or(std::env::VarError::NotPresent)
    });
    assert_eq!(cfg_isolated.instagram_owner_id, None);
    assert_eq!(
        cfg_isolated.api_auth_token.as_deref(),
        Some("secret-api-token")
    );

    // Explicit non-empty INSTAGRAM_OWNER_ID overrides default_owner_id.
    vars.insert("INSTAGRAM_OWNER_ID", "ig-shared");
    vars.insert("API_AUTH_TOKEN", "   ");
    let cfg_explicit = AppConfig::from_lookup(|k| {
        vars.get(k)
            .map(|v| (*v).to_string())
            .ok_or(std::env::VarError::NotPresent)
    });
    assert_eq!(
        cfg_explicit.instagram_owner_id.as_deref(),
        Some("ig-shared")
    );
    assert_eq!(cfg_explicit.api_auth_token, None);
}

#[tokio::test]
async fn cors_fails_closed_and_api_auth_token_protects_recipe_routes() {
    let repo = Arc::new(InMemoryRecipeRepository::new());
    let dispatcher = Arc::new(RecordingDispatcher::default());

    // 1. Empty allowed_origins derives origin from app_base_url (never wildcard).
    let config = Arc::new(AppConfig {
        app_base_url: "https://app.magician.example/sub/path".to_string(),
        allowed_origins: Vec::new(),
        api_auth_token: Some("top-secret-bearer".to_string()),
        instagram_verify_token: Some("verify-tok".to_string()),
        ..AppConfig::default()
    });
    let app = build_router(AppState {
        repo: repo.clone(),
        dispatcher: dispatcher.clone(),
        messenger: Arc::new(magician_backend::instagram::NoopInstagramMessenger),
        config,
    });

    // Allowed origin matches app_base_url origin.
    let resp = app
        .clone()
        .oneshot(
            Request::get("/healthz")
                .header("origin", "https://app.magician.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("https://app.magician.example")
    );

    // Disallowed origin gets no ACAO header (not wildcard).
    let resp = app
        .clone()
        .oneshot(
            Request::get("/healthz")
                .header("origin", "https://evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().get("access-control-allow-origin").is_none());

    // Invalid allowed_origins fails closed (empty allow list, not wildcard).
    let invalid_cors_app = build_router(AppState {
        repo: repo.clone(),
        dispatcher: dispatcher.clone(),
        messenger: Arc::new(magician_backend::instagram::NoopInstagramMessenger),
        config: Arc::new(AppConfig {
            app_base_url: "not-a-valid-url".to_string(),
            allowed_origins: vec!["bad\norigin".to_string()],
            ..AppConfig::default()
        }),
    });
    let resp = invalid_cors_app
        .oneshot(
            Request::get("/healthz")
                .header("origin", "https://evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.headers().get("access-control-allow-origin").is_none());

    // Explicit "*" enables wildcard CORS.
    let wildcard_app = build_router(AppState {
        repo: repo.clone(),
        dispatcher: dispatcher.clone(),
        messenger: Arc::new(magician_backend::instagram::NoopInstagramMessenger),
        config: Arc::new(AppConfig {
            allowed_origins: vec!["*".to_string()],
            ..AppConfig::default()
        }),
    });
    let resp = wildcard_app
        .oneshot(
            Request::get("/healthz")
                .header("origin", "https://any.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );

    // 2. API_AUTH_TOKEN enforcement on /api/recipes*, while /healthz & /api/webhook/instagram remain open.
    let seeded = repo
        .create(Recipe::new_processing(
            "default",
            "認証テスト料理",
            None,
            None,
        ))
        .await
        .unwrap();

    // Missing auth header -> 401.
    for req in [
        Request::get("/api/recipes").body(Body::empty()).unwrap(),
        Request::get(format!("/api/recipes/{}", seeded.id))
            .body(Body::empty())
            .unwrap(),
        Request::post("/api/recipes/ingest")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"caption":"カレー"}"#))
            .unwrap(),
        Request::patch(format!("/api/recipes/{}", seeded.id))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"memo":"メモ"}"#))
            .unwrap(),
        Request::delete(format!("/api/recipes/{}", seeded.id))
            .body(Body::empty())
            .unwrap(),
    ] {
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    // Wrong Bearer token -> 401.
    let resp = app
        .clone()
        .oneshot(
            Request::get("/api/recipes")
                .header("authorization", "Bearer wrong-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Valid Bearer token -> 200.
    let resp = app
        .clone()
        .oneshot(
            Request::get("/api/recipes")
                .header("authorization", "Bearer top-secret-bearer")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Webhook verify route does NOT require API_AUTH_TOKEN.
    let resp = app
        .oneshot(
            Request::get(
                "/api/webhook/instagram?hub.mode=subscribe&hub.verify_token=verify-tok&hub.challenge=ok123",
            )
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(read_text(resp).await, "ok123");
}

#[tokio::test]
async fn updated_since_inclusive_boundary_and_cook_time_upper_bound() {
    let (app, repo, _) = make_test_app();

    let created = repo
        .create(Recipe::new_processing(
            "alice",
            "境界チェック料理",
            None,
            None,
        ))
        .await
        .unwrap();

    // Inclusive boundary: updated_since == created.updated_at MUST include the recipe.
    let exact_since =
        url::form_urlencoded::byte_serialize(created.updated_at.to_rfc3339().as_bytes())
            .collect::<String>();
    let resp = app
        .clone()
        .oneshot(
            Request::get(format!("/api/recipes?updated_since={exact_since}"))
                .header("x-owner-id", "alice")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = read_json(resp).await;
    assert_eq!(body["recipes"].as_array().unwrap().len(), 1);
    assert_eq!(body["recipes"][0]["id"], created.id.to_string());

    // cook_time_minutes > i32::MAX rejected by RecipePatch validation (400 Bad Request).
    let overflow_cook_time = (i32::MAX as u32) + 1;
    let resp = app
        .oneshot(
            Request::patch(format!("/api/recipes/{}", created.id))
                .header("x-owner-id", "alice")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "cook_time_minutes": overflow_cook_time }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Repository create also rejects cook_time_minutes > i32::MAX.
    let mut bad_recipe = Recipe::new_processing("alice", "不正時間", None, None);
    bad_recipe.cook_time_minutes = Some(overflow_cook_time);
    assert!(matches!(
        repo.create(bad_recipe).await,
        Err(RepoError::Validation(
            magician_backend::domain::ValidationError::InvalidCookTime
        ))
    ));
}

#[tokio::test]
async fn pipeline_aborts_stage2_and_dm_reply_when_recipe_deleted_before_stage1_completes() {
    let repo = Arc::new(InMemoryRecipeRepository::new());
    let stage1_started = Arc::new(Notify::new());
    let stage1_gate = Arc::new(Notify::new());
    let ai = Arc::new(MockAiClient::with_stage1_barrier(
        Ok(sample_extracted("削除予定レシピ", false)),
        Ok(sample_extracted("呼ばれてはいけないStage2", false)),
        stage1_started.clone(),
        stage1_gate.clone(),
    ));
    let fetcher = Arc::new(MockMediaFetcher::ok(vec![1, 2, 3], "video/mp4"));
    let messenger = Arc::new(RecordingMessenger::default());

    let pipeline = Arc::new(RecipePipeline::new(
        repo.clone(),
        ai.clone(),
        fetcher.clone(),
        Arc::new(NoopThumbnailExtractor),
        messenger.clone(),
        "https://magician.example.com".to_string(),
    ));

    let recipe = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();

    let dispatcher = InProcessDispatcher::new(pipeline, 2);
    dispatcher
        .dispatch(PipelineJob {
            recipe_id: recipe.id,
            owner_id: "default".to_string(),
            caption: Some("パスタレシピ".to_string()),
            source_url: None,
            source_author: None,
            media_url: Some("https://cdn.example.com/reel.mp4".to_string()),
            inline_media: None,
            reply_to_instagram_sender: Some("ig_user_del".to_string()),
        })
        .await
        .unwrap();

    // Wait until Stage 1 is in progress, then delete the recipe before Stage 1 finishes.
    stage1_started.notified().await;
    assert!(repo.delete("default", recipe.id).await.unwrap());

    // Let Stage 1 complete and wait for the dispatcher to drain.
    stage1_gate.notify_one();
    assert_eq!(dispatcher.drain(Duration::from_secs(2)).await, 0);

    // Stage 2 media fetch, Stage 2 AI enrichment, and DM reply must NOT have run.
    assert!(fetcher.fetched_urls.lock().unwrap().is_empty());
    assert_eq!(*ai.seen_media_len.lock().unwrap(), None);
    assert!(messenger.replies.lock().unwrap().is_empty());
    assert!(repo.get("default", recipe.id).await.unwrap().is_none());
}

#[tokio::test]
async fn webhook_duplicate_mid_is_idempotent() {
    let (app, repo, dispatcher) = make_test_app();

    let payload = json!({
        "object": "instagram",
        "entry": [{
            "messaging": [{
                "sender": { "id": "ig_sender_dup" },
                "message": {
                    "mid": "m_idempotent_12345",
                    "attachments": [{
                        "type": "ig_reel",
                        "payload": {
                            "url": "https://lookaside.fbsbx.com/ig_messaging_cdn/dup.mp4",
                            "permalink": "https://www.instagram.com/reel/DUP123/",
                            "title": "重複防止ハンバーグ"
                        }
                    }]
                }
            }]
        }]
    });
    let raw_bytes = serde_json::to_vec(&payload).unwrap();
    let sig = sign_body("test-app-secret", &raw_bytes);

    // First delivery queues 1 job and creates 1 recipe.
    let resp1 = app
        .clone()
        .oneshot(
            Request::post("/api/webhook/instagram")
                .header("content-type", "application/json")
                .header("x-hub-signature-256", &sig)
                .body(Body::from(raw_bytes.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    assert_eq!(
        read_json(resp1).await,
        json!({ "status": "accepted", "queued": 1 })
    );

    // Redelivery with the exact same mid must NOT create another recipe or queue another job.
    let resp2 = app
        .clone()
        .oneshot(
            Request::post("/api/webhook/instagram")
                .header("content-type", "application/json")
                .header("x-hub-signature-256", &sig)
                .body(Body::from(raw_bytes))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    assert_eq!(
        read_json(resp2).await,
        json!({ "status": "accepted", "queued": 0 })
    );

    assert_eq!(dispatcher.jobs.lock().unwrap().len(), 1);
    let list = repo
        .list("default", &RecipeFilter::default())
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(
        repo.find_by_source_message_id("default", "m_idempotent_12345")
            .await
            .unwrap(),
        Some(list[0].id)
    );

    // Verify internal source_message_id is not exposed in serialized Recipe JSON.
    let resp = app
        .oneshot(
            Request::get(format!("/api/recipes/{}", list[0].id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let json_body = read_json(resp).await;
    assert!(json_body.get("source_message_id").is_none());
}

#[tokio::test]
async fn postgres_repository_roundtrip_if_configured() {
    let Ok(database_url) = std::env::var("TEST_DATABASE_URL") else {
        return;
    };
    let database_url = database_url.trim();
    if database_url.is_empty() {
        return;
    }

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(10))
        .connect(database_url)
        .await
        .expect("failed to connect to TEST_DATABASE_URL");

    let pg_repo = magician_backend::repository::PgRecipeRepository::new(pool);
    pg_repo
        .run_migrations()
        .await
        .expect("failed to run migrations against TEST_DATABASE_URL");

    let owner_a = format!("pg-test-a-{}", Uuid::new_v4());
    let owner_b = format!("pg-test-b-{}", Uuid::new_v4());
    let mid = format!("pg-mid-{}", Uuid::new_v4());

    let mut r1 = Recipe::new_processing(&owner_a, "PG味噌ラーメン", None, None)
        .with_source_message_id(Some(mid.clone()))
        .with_cover_image(Some("https://example.com/ramen.jpg".to_string()));
    r1.summary = "濃厚味噌スープ".to_string();
    r1.tags = vec!["麺類".to_string(), "夜食".to_string()];
    r1.cook_time_minutes = Some(15);
    r1.status = RecipeStatus::Ready;
    let r1 = pg_repo.create(r1).await.expect("pg create r1");
    assert_eq!(
        r1.cover_image.as_deref(),
        Some("https://example.com/ramen.jpg")
    );

    // mid deduplication: lookup + duplicate insert returns DuplicateSourceMessage.
    assert_eq!(
        pg_repo
            .find_by_source_message_id(&owner_a, &mid)
            .await
            .unwrap(),
        Some(r1.id)
    );
    let dup = Recipe::new_processing(&owner_a, "重複ラーメン", None, None)
        .with_source_message_id(Some(mid.clone()));
    assert!(matches!(
        pg_repo.create(dup).await,
        Err(RepoError::DuplicateSourceMessage(_))
    ));

    let server_ts = pg_repo.server_time().await.expect("pg server_time");
    tokio::time::sleep(Duration::from_millis(5)).await;

    let mut r2 = Recipe::new_processing(&owner_a, "PGガーリック炒飯", None, None);
    r2.summary = "パラパラ仕上げ".to_string();
    r2.tags = vec!["ご飯もの".to_string()];
    r2.status = RecipeStatus::Ready;
    let r2 = pg_repo.create(r2).await.expect("pg create r2");

    let r_b = pg_repo
        .create(Recipe::new_processing(
            &owner_b,
            "別オーナー料理",
            None,
            None,
        ))
        .await
        .expect("pg create owner_b");

    // Owner isolation & listing.
    let all_a = pg_repo
        .list(&owner_a, &RecipeFilter::default())
        .await
        .unwrap();
    assert_eq!(all_a.len(), 2);

    // Search by `q`.
    let by_q = pg_repo
        .list(
            &owner_a,
            &RecipeFilter {
                q: Some("ガーリック".to_string()),
                ..RecipeFilter::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(by_q.len(), 1);
    assert_eq!(by_q[0].id, r2.id);

    // Filter by `tag`.
    let by_tag = pg_repo
        .list(
            &owner_a,
            &RecipeFilter {
                tag: Some("麺類".to_string()),
                ..RecipeFilter::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(by_tag.len(), 1);
    assert_eq!(by_tag[0].id, r1.id);

    // Filter by `updated_since` (including exact inclusive boundary).
    let by_since = pg_repo
        .list(
            &owner_a,
            &RecipeFilter {
                updated_since: Some(server_ts),
                ..RecipeFilter::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(by_since.len(), 1);
    assert_eq!(by_since[0].id, r2.id);

    let by_exact = pg_repo
        .list(
            &owner_a,
            &RecipeFilter {
                updated_since: Some(r2.updated_at),
                ..RecipeFilter::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(by_exact.len(), 1);
    assert_eq!(by_exact[0].id, r2.id);

    // Patch without cover_image preserves existing cover_image & refreshes updated_at with clock_timestamp().
    let patched = pg_repo
        .patch(
            &owner_a,
            r1.id,
            RecipePatch {
                title: Some("特製PG味噌ラーメン".to_string()),
                cook_time_minutes: Some(Some(20)),
                memo: Some("バター追加".to_string()),
                ..RecipePatch::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(patched.title, "特製PG味噌ラーメン");
    assert_eq!(patched.cook_time_minutes, Some(20));
    assert_eq!(patched.memo, "バター追加");
    assert_eq!(
        patched.cover_image.as_deref(),
        Some("https://example.com/ramen.jpg")
    );
    assert!(patched.updated_at >= r1.updated_at);

    // Patch cover_image with a valid data URL, then clear with null (Some(None)).
    let sample_jpeg_data_url = format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0test-jpeg")
    );
    let patched_img = pg_repo
        .patch(
            &owner_a,
            r1.id,
            RecipePatch {
                cover_image: Some(Some(sample_jpeg_data_url.clone())),
                ..RecipePatch::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        patched_img.cover_image.as_deref(),
        Some(sample_jpeg_data_url.as_str())
    );

    let cleared_img = pg_repo
        .patch(
            &owner_a,
            r1.id,
            RecipePatch {
                cover_image: Some(None),
                ..RecipePatch::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cleared_img.cover_image, None);
    let reloaded_r1 = pg_repo.get(&owner_a, r1.id).await.unwrap().unwrap();
    assert_eq!(reloaded_r1.cover_image, None);

    // Setting cover_image on r2 and running update_extraction with a new candidate preserves existing cover_image in Postgres (COALESCE).
    let auto_cover_jpeg = format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0auto-thumb-jpeg")
    );
    pg_repo
        .patch(
            &owner_a,
            r2.id,
            RecipePatch {
                cover_image: Some(Some(sample_jpeg_data_url.clone())),
                ..RecipePatch::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    let extracted_r2 = pg_repo
        .update_extraction(
            &owner_a,
            r2.id,
            sample_extracted("PGガーリック炒飯・抽出済", false),
            Some(auto_cover_jpeg.clone()),
            RecipeStatus::Ready,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        extracted_r2.cover_image.as_deref(),
        Some(sample_jpeg_data_url.as_str())
    );

    // When cover_image is NULL (r1 was cleared above), update_extraction persists the auto-extracted thumbnail.
    let extracted_r1 = pg_repo
        .update_extraction(
            &owner_a,
            r1.id,
            sample_extracted("PGラーメン・自動サムネ付", false),
            Some(auto_cover_jpeg.clone()),
            RecipeStatus::Ready,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        extracted_r1.cover_image.as_deref(),
        Some(auto_cover_jpeg.as_str())
    );

    // While processing or enriching, Postgres rejects extracted-field PATCH with Conflict
    // while still permitting memo, is_favorite, and cover_image updates.
    for pending_status in [RecipeStatus::Processing, RecipeStatus::Enriching] {
        let mut pending = Recipe::new_processing(&owner_a, "PG解析中レシピ", None, None);
        pending.status = pending_status;
        let pending = pg_repo.create(pending).await.expect("pg create pending");

        for extracted_patch in [
            RecipePatch {
                title: Some("書き換え不可".to_string()),
                ..RecipePatch::default()
            },
            RecipePatch {
                summary: Some("概要変更不可".to_string()),
                ..RecipePatch::default()
            },
            RecipePatch {
                servings: Some(4.0),
                ..RecipePatch::default()
            },
            RecipePatch {
                cook_time_minutes: Some(Some(30)),
                ..RecipePatch::default()
            },
            RecipePatch {
                tags: Some(vec!["禁止".to_string()]),
                ..RecipePatch::default()
            },
            RecipePatch {
                ingredients: Some(vec![Ingredient {
                    name: "塩".to_string(),
                    amount: Some(1.0),
                    unit: "g".to_string(),
                    note: None,
                    group: None,
                }]),
                ..RecipePatch::default()
            },
            RecipePatch {
                steps: Some(vec![RecipeStep {
                    order: 1,
                    instruction: "手順変更不可".to_string(),
                    tip: None,
                }]),
                ..RecipePatch::default()
            },
        ] {
            let err = pg_repo
                .patch(&owner_a, pending.id, extracted_patch)
                .await
                .expect_err("extracted field PATCH must fail with Conflict while pending");
            assert!(matches!(err, RepoError::Conflict(_)));
        }

        let allowed = pg_repo
            .patch(
                &owner_a,
                pending.id,
                RecipePatch {
                    memo: Some("解析中メモOK".to_string()),
                    is_favorite: Some(true),
                    cover_image: Some(Some(sample_jpeg_data_url.clone())),
                    ..RecipePatch::default()
                },
            )
            .await
            .expect("memo/is_favorite/cover_image PATCH must succeed while pending")
            .unwrap();
        assert_eq!(allowed.title, "PG解析中レシピ");
        assert_eq!(allowed.memo, "解析中メモOK");
        assert!(allowed.is_favorite);
        assert_eq!(
            allowed.cover_image.as_deref(),
            Some(sample_jpeg_data_url.as_str())
        );

        assert!(pg_repo.delete(&owner_a, pending.id).await.unwrap());
    }

    // Cross-owner delete returns false; owner delete removes rows cleanly.
    assert!(!pg_repo.delete(&owner_a, r_b.id).await.unwrap());
    assert!(pg_repo.delete(&owner_a, r1.id).await.unwrap());
    assert!(pg_repo.delete(&owner_a, r2.id).await.unwrap());
    assert!(pg_repo.delete(&owner_b, r_b.id).await.unwrap());
    assert!(pg_repo.get(&owner_a, r1.id).await.unwrap().is_none());
}

#[tokio::test]
async fn cover_image_validation_patch_and_ingest_lifecycle() {
    let (app, repo, _dispatcher) = make_test_app();

    let valid_jpeg = format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0jpeg-bytes")
    );
    let valid_png = format!(
        "data:image/png;base64,{}",
        BASE64_STANDARD.encode(b"\x89PNG\r\n\x1a\npng-bytes")
    );
    let valid_webp = format!(
        "data:image/webp;base64,{}",
        BASE64_STANDARD.encode(b"RIFF\x00\x00\x00\x00WEBP")
    );

    // Exact 300,000-byte boundary succeeds; 300,001 fails.
    let prefix = "https://cdn.example.com/";
    let exact_max_url = format!("{prefix}{}", "a".repeat(300_000 - prefix.len()));
    assert_eq!(exact_max_url.len(), 300_000);
    assert!(magician_backend::domain::validate_cover_image(&exact_max_url).is_ok());
    let over_max_url = format!("{exact_max_url}a");
    assert!(magician_backend::domain::validate_cover_image(&over_max_url).is_err());

    // Uppercase data URL prefix and HTTPS scheme normalize cleanly.
    let upper_jpeg = format!(
        "DATA:IMAGE/JPEG;BASE64,{}",
        BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0jpeg-bytes")
    );
    assert_eq!(
        magician_backend::domain::validate_cover_image(&upper_jpeg).unwrap(),
        valid_jpeg
    );
    assert_eq!(
        magician_backend::domain::validate_cover_image("HTTPS://CDN.EXAMPLE.COM/Dish.jpg").unwrap(),
        "https://cdn.example.com/Dish.jpg"
    );

    // Manual ingest accepts valid cover_image and persists it.
    let resp = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("content-type", "application/json")
                .header("x-owner-id", "alice")
                .body(Body::from(
                    json!({
                        "caption": "カバー写真付き唐揚げ",
                        "cover_image": valid_jpeg
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let created_body = read_json(resp).await;
    let recipe_id = Uuid::parse_str(created_body["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        created_body["cover_image"].as_str(),
        Some(valid_jpeg.as_str())
    );

    // Extraction update preserves cover_image.
    let updated_after_extract = repo
        .update_extraction(
            "alice",
            recipe_id,
            sample_extracted("サクサク唐揚げ", false),
            None,
            RecipeStatus::Ready,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        updated_after_extract.cover_image.as_deref(),
        Some(valid_jpeg.as_str())
    );

    // PATCH omitting cover_image leaves it unchanged.
    let resp = app
        .clone()
        .oneshot(
            Request::patch(format!("/api/recipes/{recipe_id}"))
                .header("content-type", "application/json")
                .header("x-owner-id", "alice")
                .body(Body::from(json!({ "memo": "レモンを添える" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = read_json(resp).await;
    assert_eq!(body["cover_image"].as_str(), Some(valid_jpeg.as_str()));
    assert_eq!(body["memo"], "レモンを添える");

    // PATCH accepts PNG, WebP, and https:// URLs.
    for candidate in [
        valid_png.as_str(),
        valid_webp.as_str(),
        "https://cdn.example.com/dishes/karaage.jpg",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::patch(format!("/api/recipes/{recipe_id}"))
                    .header("content-type", "application/json")
                    .header("x-owner-id", "alice")
                    .body(Body::from(json!({ "cover_image": candidate }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "expected ok for {candidate}");
        let body = read_json(resp).await;
        assert_eq!(body["cover_image"].as_str(), Some(candidate));
    }

    // PATCH with explicit null clears cover_image.
    let resp = app
        .clone()
        .oneshot(
            Request::patch(format!("/api/recipes/{recipe_id}"))
                .header("content-type", "application/json")
                .header("x-owner-id", "alice")
                .body(Body::from(json!({ "cover_image": null }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = read_json(resp).await;
    assert!(body["cover_image"].is_null());

    // Reject dangerous schemes, userinfo URLs, non-standard https:, spoofed magic bytes, and oversize strings.
    let oversized_payload = "A".repeat(300_000);
    let oversized_cover = format!("data:image/jpeg;base64,{oversized_payload}");
    let invalid_cases = vec![
        "http://example.com/insecure.jpg".to_string(),
        "https://user:pass@example.com/photo.jpg".to_string(),
        "https:example.com/photo.jpg".to_string(),
        "https://example.com/photo.jpg\n".to_string(),
        "https://example.com/with space.jpg".to_string(),
        "javascript:alert(1)".to_string(),
        format!(
            "data:image/svg+xml;base64,{}",
            BASE64_STANDARD.encode(b"<svg xmlns='http://www.w3.org/2000/svg'/>")
        ),
        format!(
            "data:image/jpeg;base64,{}",
            BASE64_STANDARD.encode(b"<svg xmlns='http://www.w3.org/2000/svg'/>")
        ),
        "data:image/gif;base64,R0lGODlhAQABAAAAACw=".to_string(),
        "data:image/jpeg;base64,!!!not-base64!!!".to_string(),
        "data:image/jpeg;base64,".to_string(),
        "".to_string(),
        oversized_cover,
    ];

    for bad in &invalid_cases {
        let resp = app
            .clone()
            .oneshot(
                Request::patch(format!("/api/recipes/{recipe_id}"))
                    .header("content-type", "application/json")
                    .header("x-owner-id", "alice")
                    .body(Body::from(json!({ "cover_image": bad }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "PATCH should reject invalid cover_image: {bad}"
        );
    }

    // Repository create directly rejects invalid cover_image as well.
    let bad_recipe = Recipe::new_processing("alice", "不正画像", None, None)
        .with_cover_image(Some("javascript:alert(1)".to_string()));
    assert!(matches!(
        repo.create(bad_recipe).await,
        Err(RepoError::Validation(
            magician_backend::domain::ValidationError::InvalidCoverImage
        ))
    ));

    // Manual ingest also rejects SVG and explicit empty string cover_image.
    for bad_ingest_cover in ["data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=", ""] {
        let resp = app
            .clone()
            .oneshot(
                Request::post("/api/recipes/ingest")
                    .header("content-type", "application/json")
                    .header("x-owner-id", "alice")
                    .body(Body::from(
                        json!({
                            "caption": "危険な画像テスト",
                            "cover_image": bad_ingest_cover
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn instagram_webhook_never_persists_cover_image() {
    let (app, repo, dispatcher) = make_test_app();

    let payload = json!({
        "object": "instagram",
        "entry": [{
            "messaging": [{
                "sender": { "id": "ig_sender_cover_check" },
                "message": {
                    "mid": "m_cover_policy_1",
                    "text": "美味しそうなパスタ",
                    "attachments": [{
                        "type": "image",
                        "payload": {
                            "url": "https://scontent.cdninstagram.com/v/dish_photo.jpg"
                        }
                    }]
                }
            }]
        }]
    });
    let raw_bytes = serde_json::to_vec(&payload).unwrap();
    let sig = sign_body("test-app-secret", &raw_bytes);

    let resp = app
        .oneshot(
            Request::post("/api/webhook/instagram")
                .header("content-type", "application/json")
                .header("x-hub-signature-256", &sig)
                .body(Body::from(raw_bytes))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let list = repo
        .list("default", &RecipeFilter::default())
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].cover_image, None);

    // Webhook ingestion never persists raw Meta CDN URLs into cover_image,
    // and when auto-thumbnail extraction is disabled (NoopThumbnailExtractor), cover_image remains None.
    let job = dispatcher.jobs.lock().unwrap().pop().unwrap();
    let ai = Arc::new(MockAiClient::new(
        Some(Ok(sample_extracted("仮パスタ", false))),
        Some(Ok(sample_extracted("完成パスタ", false))),
    ));
    let fetcher = Arc::new(MockMediaFetcher::ok(
        b"\xff\xd8\xff\xe0ephemeral-ig-image".to_vec(),
        "image/jpeg",
    ));
    let messenger = Arc::new(RecordingMessenger::default());
    let pipeline = RecipePipeline::new(
        repo.clone(),
        ai,
        fetcher,
        Arc::new(NoopThumbnailExtractor),
        messenger,
        "https://magician.example.com".to_string(),
    );
    pipeline.execute(job).await;

    let final_recipe = repo.get("default", list[0].id).await.unwrap().unwrap();
    assert_eq!(final_recipe.status, RecipeStatus::Ready);
    assert_eq!(final_recipe.title, "完成パスタ");
    assert_eq!(final_recipe.cover_image, None);
}

#[tokio::test]
async fn patch_rejects_extracted_fields_while_processing_or_enriching_with_conflict() {
    let (app, repo, _dispatcher) = make_test_app();
    let valid_jpeg = format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0jpeg-bytes")
    );

    for pending_status in [RecipeStatus::Processing, RecipeStatus::Enriching] {
        let mut recipe = Recipe::new_processing("alice", "解析中の料理", None, None);
        recipe.status = pending_status;
        let created = repo.create(recipe).await.unwrap();

        let forbidden_payloads = vec![
            json!({ "title": "上書きタイトル" }),
            json!({ "summary": "上書き概要" }),
            json!({ "servings": 4 }),
            json!({ "cook_time_minutes": 25 }),
            json!({ "cook_time_minutes": null }),
            json!({ "tags": ["時短"] }),
            json!({ "ingredients": [{ "name": "塩", "amount": 1, "unit": "g" }] }),
            json!({ "steps": [{ "order": 1, "instruction": "混ぜる" }] }),
            json!({ "title": "混在パッチ", "memo": "メモも同時" }),
        ];

        for payload in forbidden_payloads {
            let resp = app
                .clone()
                .oneshot(
                    Request::patch(format!("/api/recipes/{}", created.id))
                        .header("content-type", "application/json")
                        .header("x-owner-id", "alice")
                        .body(Body::from(payload.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::CONFLICT,
                "expected 409 Conflict for status={pending_status} payload={payload}"
            );
        }

        // Another owner must receive 404 Not Found (never 409 Conflict leaking status).
        let other_owner_resp = app
            .clone()
            .oneshot(
                Request::patch(format!("/api/recipes/{}", created.id))
                    .header("content-type", "application/json")
                    .header("x-owner-id", "bob")
                    .body(Body::from(json!({ "title": "他オーナー書換" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(other_owner_resp.status(), StatusCode::NOT_FOUND);

        // Verify none of the rejected patches mutated the stored record.
        let unchanged = repo.get("alice", created.id).await.unwrap().unwrap();
        assert_eq!(unchanged.title, "解析中の料理");
        assert_eq!(unchanged.memo, "");

        // Non-extracted fields (memo, is_favorite, cover_image) remain editable while pending.
        let resp = app
            .clone()
            .oneshot(
                Request::patch(format!("/api/recipes/{}", created.id))
                    .header("content-type", "application/json")
                    .header("x-owner-id", "alice")
                    .body(Body::from(
                        json!({
                            "memo": "解析中でもメモ保存OK",
                            "is_favorite": true,
                            "cover_image": valid_jpeg
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        assert_eq!(body["memo"], "解析中でもメモ保存OK");
        assert_eq!(body["is_favorite"], true);
        assert_eq!(body["cover_image"].as_str(), Some(valid_jpeg.as_str()));
        assert_eq!(body["title"], "解析中の料理");
    }

    // Once failed or ready, extracted fields can be edited via PATCH.
    for editable_status in [RecipeStatus::Failed, RecipeStatus::Ready] {
        let mut recipe = Recipe::new_processing("alice", "編集可能料理", None, None);
        recipe.status = editable_status;
        let created = repo.create(recipe).await.unwrap();

        let resp = app
            .clone()
            .oneshot(
                Request::patch(format!("/api/recipes/{}", created.id))
                    .header("content-type", "application/json")
                    .header("x-owner-id", "alice")
                    .body(Body::from(json!({ "title": "編集後タイトル" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        assert_eq!(body["title"], "編集後タイトル");
    }
}

// ---------------------------------------------------------------------------
// Issue #6: Passcode login, signed session tokens, rate limiting, error sanitization
// ---------------------------------------------------------------------------

#[test]
fn session_token_signing_verification_expiry_and_rotation_invalidation() {
    let secret_v1 = "owner-passcode-v1";
    let secret_v2 = "owner-passcode-v2";
    let now = chrono::DateTime::parse_from_rfc3339("2026-12-28T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    let issued = issue_session_token(secret_v1, now).expect("session token should be issued");
    let parts: Vec<&str> = issued.token.split('.').collect();
    assert_eq!(parts.len(), 4);
    assert_eq!(parts[0], "v1");
    assert_eq!(
        parts[1].parse::<i64>().unwrap(),
        now.timestamp() + SESSION_TTL_SECS
    );
    assert_eq!(parts[2].len(), 32);
    assert_eq!(parts[3].len(), 64);
    assert_eq!(
        issued.expires_at.timestamp(),
        now.timestamp() + SESSION_TTL_SECS
    );

    // Valid before expiration.
    assert!(verify_session_token(
        secret_v1,
        &issued.token,
        now.timestamp()
    ));
    assert!(verify_session_token(
        secret_v1,
        &issued.token,
        issued.expires_at.timestamp() - 1
    ));

    // Rejected at and after expiration.
    assert!(!verify_session_token(
        secret_v1,
        &issued.token,
        issued.expires_at.timestamp()
    ));
    assert!(!verify_session_token(
        secret_v1,
        &issued.token,
        issued.expires_at.timestamp() + 60
    ));

    // Rotating API_AUTH_TOKEN immediately invalidates previously issued tokens.
    assert!(!verify_session_token(
        secret_v2,
        &issued.token,
        now.timestamp()
    ));
    assert!(!verify_bearer_credentials(
        secret_v2,
        &issued.token,
        now.timestamp()
    ));

    // Direct API_AUTH_TOKEN remains accepted alongside signed session tokens.
    assert!(verify_bearer_credentials(
        secret_v1,
        &issued.token,
        now.timestamp()
    ));
    assert!(verify_bearer_credentials(
        secret_v1,
        secret_v1,
        now.timestamp()
    ));
    assert!(!verify_bearer_credentials(
        secret_v1,
        "wrong-passcode",
        now.timestamp()
    ));

    // Tampered version, exp, nonce, or signature must fail.
    let tampered_version = format!("v2.{}.{}.{}", parts[1], parts[2], parts[3]);
    let tampered_exp = format!(
        "v1.{}.{}.{}",
        now.timestamp() + 999_999_999,
        parts[2],
        parts[3]
    );
    let tampered_nonce = format!("v1.{}.{:0>32}.{}", parts[1], "0", parts[3]);
    let mut bad_sig = parts[3].to_string();
    let flip = if bad_sig.starts_with('a') { 'b' } else { 'a' };
    bad_sig.replace_range(0..1, &flip.to_string());
    let tampered_sig = format!("v1.{}.{}.{}", parts[1], parts[2], bad_sig);

    for bad in [
        tampered_version,
        tampered_exp,
        tampered_nonce,
        tampered_sig,
        "v1.notanumber.0123456789abcdef0123456789abcdef.00".to_string(),
        format!("{}.extra", issued.token),
    ] {
        assert!(
            !verify_session_token(secret_v1, &bad, now.timestamp()),
            "expected invalid token to be rejected: {bad}"
        );
    }

    // Deterministic signing helper validates exp & nonce boundaries.
    let deterministic = sign_session_token_with_nonce(
        secret_v1,
        now.timestamp() + 3600,
        "0123456789abcdef0123456789abcdef",
    )
    .unwrap();
    assert!(verify_session_token(
        secret_v1,
        &deterministic,
        now.timestamp()
    ));
    assert!(sign_session_token_with_nonce("", 100, "0123456789abcdef0123456789abcdef").is_none());
    assert!(sign_session_token_with_nonce(secret_v1, 100, "short").is_none());
}

#[test]
fn rate_limiter_bounds_tracked_keys_and_extracts_client_ip() {
    let limiter = SlidingWindowLimiter::with_capacity(Duration::from_secs(60), 2, 3);
    let t0 = std::time::Instant::now();

    for i in 0..10 {
        let key = format!("198.51.100.{i}");
        assert!(limiter
            .check_and_record(&key, t0 + Duration::from_millis(i as u64))
            .is_ok());
        assert!(limiter.tracked_keys() <= 3);
    }

    // X-Forwarded-For extraction ignores non-IP spoofing and picks rightmost public IP.
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "x-forwarded-for",
        " 203.0.113.42, 10.0.0.1, 169.254.1.1 ".parse().unwrap(),
    );
    assert_eq!(
        extract_client_ip(&headers, Some(IpAddr::V4(Ipv4Addr::LOCALHOST))),
        "203.0.113.42"
    );

    // Attacker spoofing leftmost public IP cannot bypass Cloud Run rightmost GFE IP.
    let mut spoofed_headers = axum::http::HeaderMap::new();
    spoofed_headers.insert("x-forwarded-for", "1.1.1.1, 203.0.113.99".parse().unwrap());
    assert_eq!(extract_client_ip(&spoofed_headers, None), "203.0.113.99");

    // Arbitrary non-IP header values are ignored and fall back to ConnectInfo / "unknown".
    let mut garbage_headers = axum::http::HeaderMap::new();
    garbage_headers.insert("x-forwarded-for", "spoof-bucket-123".parse().unwrap());
    assert_eq!(
        extract_client_ip(
            &garbage_headers,
            Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7)))
        ),
        "192.0.2.7"
    );
    assert_eq!(extract_client_ip(&garbage_headers, None), "unknown");

    let mut ipv6_headers = axum::http::HeaderMap::new();
    ipv6_headers.insert("x-forwarded-for", "2001:db8::1, 10.0.0.2".parse().unwrap());
    assert_eq!(extract_client_ip(&ipv6_headers, None), "2001:db8::1");

    let empty = axum::http::HeaderMap::new();
    assert_eq!(
        extract_client_ip(&empty, Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7)))),
        "192.0.2.7"
    );
    assert_eq!(extract_client_ip(&empty, None), "unknown");
}

#[tokio::test]
async fn auth_endpoints_when_api_auth_token_unset() {
    let (app, _, _) = make_test_app();

    let status_resp = app
        .clone()
        .oneshot(
            Request::get("/api/auth/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    assert_eq!(
        read_json(status_resp).await,
        json!({ "auth_required": false, "authenticated": true })
    );

    let login_resp = app
        .oneshot(
            Request::post("/api/auth/login")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "passcode": "" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login_resp.status(), StatusCode::OK);
    assert_eq!(
        read_json(login_resp).await,
        json!({
            "auth_required": false,
            "token": null,
            "expires_at": null
        })
    );
}

#[tokio::test]
async fn auth_login_status_session_rotation_and_bruteforce_lockout() {
    let repo = Arc::new(InMemoryRecipeRepository::new());
    let dispatcher = Arc::new(RecordingDispatcher::default());

    let app_v1 = build_router(AppState {
        repo: repo.clone(),
        dispatcher: dispatcher.clone(),
        messenger: Arc::new(magician_backend::instagram::NoopInstagramMessenger),
        config: Arc::new(AppConfig {
            api_auth_token: Some("cozy-kitchen-passcode".to_string()),
            ..AppConfig::default()
        }),
    });

    // 1. Unauthenticated /api/auth/status reports auth_required=true, authenticated=false.
    let resp = app_v1
        .clone()
        .oneshot(
            Request::get("/api/auth/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        read_json(resp).await,
        json!({ "auth_required": true, "authenticated": false })
    );

    // 2. Wrong passcode returns 401 {"error": "invalid passcode"}.
    let bad_resp = app_v1
        .clone()
        .oneshot(
            Request::post("/api/auth/login")
                .header("content-type", "application/json")
                .header("x-forwarded-for", "203.0.113.10")
                .body(Body::from(json!({ "passcode": "wrong-1" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        read_json(bad_resp).await,
        json!({ "error": "invalid passcode" })
    );

    // 3. Valid passcode succeeds, clears failure history, and issues signed session token.
    let ok_resp = app_v1
        .clone()
        .oneshot(
            Request::post("/api/auth/login")
                .header("content-type", "application/json")
                .header("x-forwarded-for", "203.0.113.10")
                .body(Body::from(
                    json!({ "passcode": "cozy-kitchen-passcode" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let login_body = read_json(ok_resp).await;
    assert_eq!(login_body["auth_required"], true);
    let session_token = login_body["token"].as_str().unwrap().to_string();
    assert!(session_token.starts_with("v1."));
    let expires_at =
        chrono::DateTime::parse_from_rfc3339(login_body["expires_at"].as_str().unwrap())
            .expect("expires_at must be valid RFC3339");
    assert!(expires_at.timestamp() > Utc::now().timestamp() + SESSION_TTL_SECS - 60);

    // 4. Signed session token is accepted by /api/auth/status and /api/recipes.
    let status_authed = app_v1
        .clone()
        .oneshot(
            Request::get("/api/auth/status")
                .header("authorization", format!("Bearer {session_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(status_authed.status(), StatusCode::OK);
    assert_eq!(
        read_json(status_authed).await,
        json!({ "auth_required": true, "authenticated": true })
    );

    let recipes_resp = app_v1
        .clone()
        .oneshot(
            Request::get("/api/recipes")
                .header("authorization", format!("Bearer {session_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(recipes_resp.status(), StatusCode::OK);

    // 5. Rotating API_AUTH_TOKEN invalidates previously issued session tokens immediately.
    let app_v2 = build_router(AppState {
        repo: repo.clone(),
        dispatcher: dispatcher.clone(),
        messenger: Arc::new(magician_backend::instagram::NoopInstagramMessenger),
        config: Arc::new(AppConfig {
            api_auth_token: Some("rotated-passcode-v2".to_string()),
            ..AppConfig::default()
        }),
    });
    let rotated_recipes_resp = app_v2
        .clone()
        .oneshot(
            Request::get("/api/recipes")
                .header("authorization", format!("Bearer {session_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rotated_recipes_resp.status(), StatusCode::UNAUTHORIZED);

    let rotated_status_resp = app_v2
        .oneshot(
            Request::get("/api/auth/status")
                .header("authorization", format!("Bearer {session_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        read_json(rotated_status_resp).await,
        json!({ "auth_required": true, "authenticated": false })
    );

    // 6. Brute-force lockout: 5 failed attempts from one IP -> 6th returns 429 + Retry-After.
    for attempt in 0..5 {
        let resp = app_v1
            .clone()
            .oneshot(
                Request::post("/api/auth/login")
                    .header("content-type", "application/json")
                    .header("x-forwarded-for", "198.51.100.77, 10.0.0.1")
                    .body(Body::from(
                        json!({ "passcode": format!("guess-{attempt}") }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    // Even a valid passcode from the locked-out IP returns 429 with Retry-After.
    let locked_resp = app_v1
        .clone()
        .oneshot(
            Request::post("/api/auth/login")
                .header("content-type", "application/json")
                .header("x-forwarded-for", "198.51.100.77, 10.0.0.2")
                .body(Body::from(
                    json!({ "passcode": "cozy-kitchen-passcode" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(locked_resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry_after: u64 = locked_resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok())
        .expect("429 response must include numeric Retry-After header");
    assert!(retry_after >= 1);

    // A different client IP is NOT affected by the lockout.
    let other_ip_resp = app_v1
        .clone()
        .oneshot(
            Request::post("/api/auth/login")
                .header("content-type", "application/json")
                .header("x-forwarded-for", "198.51.100.88")
                .body(Body::from(
                    json!({ "passcode": "cozy-kitchen-passcode" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(other_ip_resp.status(), StatusCode::OK);

    // 7. Brute-force via /api/auth/status or /api/recipes Bearer header is also locked out after 5 failures.
    for attempt in 0..5 {
        let resp = app_v1
            .clone()
            .oneshot(
                Request::get("/api/auth/status")
                    .header("x-forwarded-for", "198.51.100.90")
                    .header("authorization", format!("Bearer wrong-guess-{attempt}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            read_json(resp).await,
            json!({ "auth_required": true, "authenticated": false })
        );
    }

    let status_locked = app_v1
        .clone()
        .oneshot(
            Request::get("/api/auth/status")
                .header("x-forwarded-for", "198.51.100.90")
                .header("authorization", "Bearer cozy-kitchen-passcode")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(status_locked.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(status_locked.headers().get("retry-after").is_some());

    let recipes_locked = app_v1
        .clone()
        .oneshot(
            Request::get("/api/recipes")
                .header("x-forwarded-for", "198.51.100.90")
                .header("authorization", "Bearer cozy-kitchen-passcode")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(recipes_locked.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(recipes_locked.headers().get("retry-after").is_some());

    // 8. /api/auth/login rejects oversized (>4 KiB) payloads with 413 Payload Too Large.
    let huge_body = json!({ "passcode": "x".repeat(8192) }).to_string();
    let huge_resp = app_v1
        .oneshot(
            Request::post("/api/auth/login")
                .header("content-type", "application/json")
                .header("x-forwarded-for", "198.51.100.91")
                .body(Body::from(huge_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(huge_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn recipe_ingest_and_api_rate_limits_return_429_with_retry_after() {
    let (app, _, _) = make_test_app();

    // 1. POST /api/recipes/ingest allows 20 requests / 10 min per IP, 21st -> 429.
    for i in 0..20 {
        let resp = app
            .clone()
            .oneshot(
                Request::post("/api/recipes/ingest")
                    .header("content-type", "application/json")
                    .header("x-forwarded-for", "203.0.113.50")
                    .body(Body::from(
                        json!({ "caption": format!("カレーレシピ {i}") }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
    }

    let ingest_limited = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("content-type", "application/json")
                .header("x-forwarded-for", "203.0.113.50")
                .body(Body::from(json!({ "caption": "21件目" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ingest_limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(ingest_limited.headers().get("retry-after").is_some());

    // Different IP still allowed for ingest.
    let other_ip_ingest = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("content-type", "application/json")
                .header("x-forwarded-for", "203.0.113.51")
                .body(Body::from(json!({ "caption": "別IP" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(other_ip_ingest.status(), StatusCode::ACCEPTED);

    // 2. Other /api/recipes* routes allow 120 requests / min per IP, 121st -> 429.
    for _ in 0..120 {
        let resp = app
            .clone()
            .oneshot(
                Request::get("/api/recipes")
                    .header("x-forwarded-for", "203.0.113.60")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    let api_limited = app
        .oneshot(
            Request::get("/api/recipes")
                .header("x-forwarded-for", "203.0.113.60")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(api_limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(api_limited.headers().get("retry-after").is_some());
}

struct TypedErrorAiClient {
    kind: &'static str,
}

#[async_trait]
impl RecipeAiClient for TypedErrorAiClient {
    async fn extract_from_text(
        &self,
        _input: &TextExtractionRequest,
    ) -> Result<ExtractedRecipe, AiError> {
        Err(match self.kind {
            "payload" => AiError::PayloadTooLarge(14 * 1024 * 1024),
            "ssrf" => AiError::SsrfBlocked("blocked IPv4 target: 169.254.169.254".to_string()),
            "media" => AiError::MediaFetch("CDN returned 403 Forbidden".to_string()),
            "config" => AiError::Config("GEMINI_API_KEY is not configured".to_string()),
            _ => AiError::Http(
                "{\"error\":{\"message\":\"RAW_UPSTREAM_SECRET_DETAIL\"}}".to_string(),
            ),
        })
    }

    async fn enrich_with_media(
        &self,
        _input: &MediaEnrichmentRequest,
    ) -> Result<ExtractedRecipe, AiError> {
        self.extract_from_text(&TextExtractionRequest {
            caption: None,
            source_url: None,
            source_author: None,
        })
        .await
    }
}

#[tokio::test]
async fn gemini_upstream_errors_are_sanitized_before_persisting_to_recipe() {
    // 1. Real GeminiClient against local mock server returning raw upstream JSON/HTML body.
    let mock_router = axum::Router::new().fallback(|| async {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error":{"code":500,"message":"INTERNAL_PROJECT_12345_QUOTA_SECRET","html":"<html>trace</html>"}}"#,
        )
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });

    let gemini = Arc::new(GeminiClient::new(
        reqwest::Client::new(),
        Some("test-gemini-key".to_string()),
        "gemini-3.5-flash-lite".to_string(),
        "gemini-3.5-flash-lite".to_string(),
        format!("http://{addr}/v1beta"),
    ));

    let raw_err = gemini
        .extract_from_text(&TextExtractionRequest {
            caption: Some("オムライス".to_string()),
            source_url: None,
            source_author: None,
        })
        .await
        .expect_err("mock HTTP 500 must fail");
    let raw_err_str = raw_err.to_string();
    assert!(!raw_err_str.contains("INTERNAL_PROJECT_12345_QUOTA_SECRET"));
    assert!(!raw_err_str.contains("<html>"));

    let repo = Arc::new(InMemoryRecipeRepository::new());
    let pipeline = RecipePipeline::new(
        repo.clone(),
        gemini,
        Arc::new(MockMediaFetcher::err("unused")),
        Arc::new(NoopThumbnailExtractor),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    );
    let recipe = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    pipeline
        .execute(PipelineJob {
            recipe_id: recipe.id,
            owner_id: "default".to_string(),
            caption: Some("オムライス".to_string()),
            source_url: None,
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;

    let failed = repo.get("default", recipe.id).await.unwrap().unwrap();
    assert_eq!(failed.status, RecipeStatus::Failed);
    let msg = failed.error_message.as_deref().unwrap_or("");
    assert!(msg.contains("AIによるレシピ解析に失敗しました"));
    assert!(!msg.contains("INTERNAL_PROJECT_12345_QUOTA_SECRET"));
    assert!(!msg.contains("500"));
    assert!(!msg.contains("<html>"));

    server_handle.abort();

    // 2. Distinct safe Japanese messages for PayloadTooLarge, SsrfBlocked, MediaFetch, Config.
    for (kind, expected_fragment, forbidden_fragment) in [
        ("payload", "サイズが大きすぎる", "14680064"),
        ("ssrf", "セキュリティ上の制限", "169.254.169.254"),
        ("media", "メディアの取得に失敗", "403 Forbidden"),
        ("config", "AI解析の設定が未完了", "GEMINI_API_KEY"),
    ] {
        let ai = Arc::new(TypedErrorAiClient { kind });
        let p = RecipePipeline::new(
            repo.clone(),
            ai,
            Arc::new(MockMediaFetcher::err("unused")),
            Arc::new(NoopThumbnailExtractor),
            Arc::new(RecordingMessenger::default()),
            "https://magician.example.com".to_string(),
        );
        let rec = repo
            .create(Recipe::new_processing("default", "テスト", None, None))
            .await
            .unwrap();
        p.execute(PipelineJob {
            recipe_id: rec.id,
            owner_id: "default".to_string(),
            caption: Some("メモ".to_string()),
            source_url: None,
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
        let stored = repo.get("default", rec.id).await.unwrap().unwrap();
        assert_eq!(stored.status, RecipeStatus::Failed);
        let stored_msg = stored.error_message.as_deref().unwrap_or("");
        assert!(
            stored_msg.contains(expected_fragment),
            "kind={kind} expected '{expected_fragment}' in '{stored_msg}'"
        );
        assert!(
            !stored_msg.contains(forbidden_fragment),
            "kind={kind} leaked '{forbidden_fragment}' in '{stored_msg}'"
        );
    }
}

// ---------------------------------------------------------------------------
// Auto cover thumbnail extraction tests
// ---------------------------------------------------------------------------

struct MockThumbnailExtractor {
    result: Mutex<Option<String>>,
    seen_hints: Mutex<Vec<Option<f64>>>,
    seen_mimes: Mutex<Vec<String>>,
}

impl MockThumbnailExtractor {
    fn returning(value: Option<String>) -> Self {
        Self {
            result: Mutex::new(value),
            seen_hints: Mutex::new(Vec::new()),
            seen_mimes: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl ThumbnailExtractor for MockThumbnailExtractor {
    async fn extract_cover_image(
        &self,
        media: &TemporaryMedia,
        hint_seconds: Option<f64>,
    ) -> Option<String> {
        self.seen_hints.lock().unwrap().push(hint_seconds);
        self.seen_mimes
            .lock()
            .unwrap()
            .push(media.mime_type.clone());
        self.result.lock().unwrap().clone()
    }
}

#[test]
fn cover_timestamp_seconds_parsing_sanitization_and_seek_candidates() {
    // Direct numeric sanitization boundary cases.
    assert_eq!(sanitize_cover_timestamp_seconds(None), None);
    assert_eq!(sanitize_cover_timestamp_seconds(Some(0.0)), Some(0.0));
    assert_eq!(sanitize_cover_timestamp_seconds(Some(-0.0)), Some(0.0));
    assert_eq!(sanitize_cover_timestamp_seconds(Some(12.5)), Some(12.5));
    assert_eq!(sanitize_cover_timestamp_seconds(Some(600.0)), Some(600.0));
    assert_eq!(sanitize_cover_timestamp_seconds(Some(-0.01)), None);
    assert_eq!(sanitize_cover_timestamp_seconds(Some(-10.0)), None);
    assert_eq!(sanitize_cover_timestamp_seconds(Some(600.01)), None);
    assert_eq!(sanitize_cover_timestamp_seconds(Some(f64::NAN)), None);
    assert_eq!(sanitize_cover_timestamp_seconds(Some(f64::INFINITY)), None);
    assert_eq!(
        sanitize_cover_timestamp_seconds(Some(f64::NEG_INFINITY)),
        None
    );

    // JSON response parsing handles valid numbers, null, missing field, out-of-range, and unexpected types.
    let make_json = |extra_field: &str| {
        format!(
            r#"{{
                "title": "極上オムライス",
                "summary": "ふわとろ卵のオムライス",
                "servings": 2,
                "cook_time_minutes": 15,
                "tags": ["洋食"],
                "ingredients": [{{"name": "卵", "amount": 3, "unit": "個"}}],
                "steps": [{{"order": 1, "instruction": "卵を焼く"}}],
                "is_generated_recipe": false{extra_field}
            }}"#
        )
    };

    let valid =
        parse_and_validate_gemini_response(&make_json(r#", "cover_timestamp_seconds": 12.5"#))
            .expect("valid timestamp must parse");
    assert_eq!(valid.cover_timestamp_seconds, Some(12.5));

    let zero = parse_and_validate_gemini_response(&make_json(r#", "cover_timestamp_seconds": 0"#))
        .expect("zero timestamp must parse");
    assert_eq!(zero.cover_timestamp_seconds, Some(0.0));

    let null_ts =
        parse_and_validate_gemini_response(&make_json(r#", "cover_timestamp_seconds": null"#))
            .expect("null timestamp must parse");
    assert_eq!(null_ts.cover_timestamp_seconds, None);

    let missing_ts = parse_and_validate_gemini_response(&make_json(""))
        .expect("missing cover_timestamp_seconds must preserve backward compatibility");
    assert_eq!(missing_ts.cover_timestamp_seconds, None);

    for bad_field in [
        r#", "cover_timestamp_seconds": -3.5"#,
        r#", "cover_timestamp_seconds": 601.0"#,
        r#", "cover_timestamp_seconds": "12.5""#,
        r#", "cover_timestamp_seconds": true"#,
    ] {
        let parsed = parse_and_validate_gemini_response(&make_json(bad_field))
            .expect("invalid cover_timestamp_seconds must not break recipe JSON parsing");
        assert_eq!(parsed.title, "極上オムライス");
        assert_eq!(
            parsed.cover_timestamp_seconds, None,
            "expected None for {bad_field}"
        );
    }

    // Seek candidates priority and deduplication.
    assert_eq!(build_seek_candidates(Some(12.5)), vec![12.5, 1.0, 0.0]);
    assert_eq!(build_seek_candidates(Some(1.0)), vec![1.0, 0.0]);
    assert_eq!(build_seek_candidates(Some(0.0)), vec![0.0, 1.0]);
    assert_eq!(build_seek_candidates(None), vec![1.0, 0.0]);
    assert_eq!(build_seek_candidates(Some(-5.0)), vec![1.0, 0.0]);
    assert_eq!(build_seek_candidates(Some(f64::NAN)), vec![1.0, 0.0]);
}

#[test]
fn config_auto_cover_thumbnail_flag_parsing() {
    let default_cfg = AppConfig::from_lookup(|_| Err(std::env::VarError::NotPresent));
    assert!(default_cfg.auto_cover_thumbnail);

    for falsy in ["false", "FALSE", "0", "no", "off", "  false  "] {
        let cfg = AppConfig::from_lookup(|k| {
            if k == "AUTO_COVER_THUMBNAIL" {
                Ok(falsy.to_string())
            } else {
                Err(std::env::VarError::NotPresent)
            }
        });
        assert!(!cfg.auto_cover_thumbnail, "expected false for '{falsy}'");
    }

    for truthy in ["true", "TRUE", "1", "yes", "on", "invalid-fallback"] {
        let cfg = AppConfig::from_lookup(|k| {
            if k == "AUTO_COVER_THUMBNAIL" {
                Ok(truthy.to_string())
            } else {
                Err(std::env::VarError::NotPresent)
            }
        });
        assert!(cfg.auto_cover_thumbnail, "expected true for '{truthy}'");
    }
}

#[tokio::test]
async fn pipeline_stage2_auto_thumbnail_save_preserve_existing_and_best_effort_failure() {
    let auto_jpeg = format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0auto-extracted-frame")
    );
    let user_jpeg = format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0user-uploaded-cover")
    );

    // 1. Stage 2 succeeds -> hint_seconds forwarded to ThumbnailExtractor & cover_image persisted.
    let repo = Arc::new(InMemoryRecipeRepository::new());
    let mut stage2_recipe = sample_extracted("動画から抽出した鶏チャーシュー", false);
    stage2_recipe.cover_timestamp_seconds = Some(14.25);
    let ai = Arc::new(MockAiClient::new(
        Some(Ok(sample_extracted("仮タイトル", false))),
        Some(Ok(stage2_recipe)),
    ));
    let fetcher = Arc::new(MockMediaFetcher::ok(vec![0, 0, 0, 24], "video/mp4"));
    let extractor = Arc::new(MockThumbnailExtractor::returning(Some(auto_jpeg.clone())));
    let messenger = Arc::new(RecordingMessenger::default());

    let pipeline = RecipePipeline::new(
        repo.clone(),
        ai,
        fetcher,
        extractor.clone(),
        messenger,
        "https://magician.example.com".to_string(),
    );

    let created = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    pipeline
        .execute(PipelineJob {
            recipe_id: created.id,
            owner_id: "default".to_string(),
            caption: Some("絶品鶏チャーシュー".to_string()),
            source_url: Some("https://www.instagram.com/reel/THUMB1/".to_string()),
            source_author: Some("cook_user".to_string()),
            media_url: Some("https://scontent.cdninstagram.com/v/reel.mp4".to_string()),
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;

    let saved = repo.get("default", created.id).await.unwrap().unwrap();
    assert_eq!(saved.status, RecipeStatus::Ready);
    assert_eq!(saved.title, "動画から抽出した鶏チャーシュー");
    assert_eq!(saved.cover_image.as_deref(), Some(auto_jpeg.as_str()));
    assert_eq!(*extractor.seen_hints.lock().unwrap(), vec![Some(14.25)]);
    assert_eq!(
        *extractor.seen_mimes.lock().unwrap(),
        vec!["video/mp4".to_string()]
    );

    // 2. Existing user-specified cover_image must NOT be overwritten by Stage 2 auto thumbnail.
    let preset_recipe = repo
        .create(
            Recipe::new_processing("default", "手動写真付き", None, None)
                .with_cover_image(Some(user_jpeg.clone())),
        )
        .await
        .unwrap();
    let ai_preset = Arc::new(MockAiClient::new(
        None,
        Some(Ok(sample_extracted("手動写真付き・解析済", false))),
    ));
    let pipeline_preset = RecipePipeline::new(
        repo.clone(),
        ai_preset,
        Arc::new(MockMediaFetcher::ok(vec![1, 2, 3], "image/jpeg")),
        Arc::new(MockThumbnailExtractor::returning(Some(auto_jpeg.clone()))),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    );
    pipeline_preset
        .execute(PipelineJob {
            recipe_id: preset_recipe.id,
            owner_id: "default".to_string(),
            caption: None,
            source_url: None,
            source_author: None,
            media_url: Some("https://scontent.cdninstagram.com/v/pic.jpg".to_string()),
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;

    let preserved = repo
        .get("default", preset_recipe.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(preserved.status, RecipeStatus::Ready);
    assert_eq!(preserved.cover_image.as_deref(), Some(user_jpeg.as_str()));

    // 3. Thumbnail extraction failure (None or invalid output) must still save recipe as Ready.
    for broken_output in [None, Some("javascript:alert(1)".to_string())] {
        let rec = repo
            .create(Recipe::new_processing("default", "失敗許容", None, None))
            .await
            .unwrap();
        let p = RecipePipeline::new(
            repo.clone(),
            Arc::new(MockAiClient::new(
                None,
                Some(Ok(sample_extracted("サムネ失敗でも保存OK", false))),
            )),
            Arc::new(MockMediaFetcher::ok(vec![9, 9, 9], "video/mp4")),
            Arc::new(MockThumbnailExtractor::returning(broken_output)),
            Arc::new(RecordingMessenger::default()),
            "https://magician.example.com".to_string(),
        );
        p.execute(PipelineJob {
            recipe_id: rec.id,
            owner_id: "default".to_string(),
            caption: None,
            source_url: None,
            source_author: None,
            media_url: Some("https://scontent.cdninstagram.com/v/broken.mp4".to_string()),
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;

        let saved_rec = repo.get("default", rec.id).await.unwrap().unwrap();
        assert_eq!(saved_rec.status, RecipeStatus::Ready);
        assert_eq!(saved_rec.title, "サムネ失敗でも保存OK");
        assert_eq!(saved_rec.cover_image, None);
    }
}

#[tokio::test]
async fn ffmpeg_thumbnail_extractor_real_video_image_fallback_and_raii_cleanup() {
    let probe_status = std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if !matches!(probe_status, Ok(status) if status.success()) {
        eprintln!("skipping ffmpeg_thumbnail_extractor_real_video_image_fallback_and_raii_cleanup: ffmpeg not installed");
        return;
    }

    let test_dir = std::env::temp_dir().join(format!("magician-thumb-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&test_dir).expect("create test temp dir");
    struct DirCleanup(std::path::PathBuf);
    impl Drop for DirCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _dir_cleanup = DirCleanup(test_dir.clone());

    let extract_tmp_dir = test_dir.join("work");
    std::fs::create_dir_all(&extract_tmp_dir).expect("create extractor work dir");

    let count_work_files = || -> usize {
        std::fs::read_dir(&extract_tmp_dir)
            .expect("read extractor work dir")
            .count()
    };

    // Generate a 2-second 9:16 portrait MP4 video (540x960) via ffmpeg.
    let video_path = test_dir.join("sample_reel.mp4");
    let video_gen = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=540x960:rate=10:duration=2",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "mpeg4",
        ])
        .arg(&video_path)
        .status()
        .expect("run ffmpeg to generate sample video");
    assert!(video_gen.success(), "sample mp4 generation must succeed");
    let video_bytes = std::fs::read(&video_path).expect("read sample video");

    // Generate an oversized RGBA PNG image (1200x1600) to verify resize + pixel format conversion.
    let png_path = test_dir.join("sample_dish.png");
    let png_gen = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1200x1600:rate=1:duration=1",
            "-frames:v",
            "1",
            "-pix_fmt",
            "rgba",
        ])
        .arg(&png_path)
        .status()
        .expect("run ffmpeg to generate sample png");
    assert!(png_gen.success(), "sample png generation must succeed");
    let png_bytes = std::fs::read(&png_path).expect("read sample png");

    let extractor = FfmpegThumbnailExtractor::new().with_temp_dir(extract_tmp_dir.clone());

    // 1. Video extraction at an in-range timestamp hint.
    let video_media = TemporaryMedia {
        bytes: video_bytes,
        mime_type: "video/mp4".to_string(),
    };
    let thumb_at_hint = extractor
        .extract_cover_image(&video_media, Some(1.2))
        .await
        .expect("video thumbnail should be extracted at valid hint");
    assert!(thumb_at_hint.starts_with("data:image/jpeg;base64,"));
    assert!(magician_backend::domain::validate_cover_image(&thumb_at_hint).is_ok());
    assert_eq!(
        count_work_files(),
        0,
        "temp video file must be cleaned up by RAII"
    );

    // 2. Video extraction when hint exceeds duration (e.g. 99s on a 2s clip) -> fallback succeeds.
    let thumb_fallback = extractor
        .extract_cover_image(&video_media, Some(99.0))
        .await
        .expect("video thumbnail should fall back to 1.0s/0.0s when hint exceeds duration");
    assert!(thumb_fallback.starts_with("data:image/jpeg;base64,"));
    assert!(magician_backend::domain::validate_cover_image(&thumb_fallback).is_ok());
    assert_eq!(
        count_work_files(),
        0,
        "temp video file must be cleaned up after fallback"
    );

    // 3. Image extraction from RGBA PNG -> valid resized JPEG data URL.
    let png_media = TemporaryMedia {
        bytes: png_bytes,
        mime_type: "image/png".to_string(),
    };
    let image_thumb = extractor
        .extract_cover_image(&png_media, None)
        .await
        .expect("PNG image thumbnail should be extracted as JPEG");
    assert!(image_thumb.starts_with("data:image/jpeg;base64,"));
    assert!(magician_backend::domain::validate_cover_image(&image_thumb).is_ok());
    assert_eq!(
        count_work_files(),
        0,
        "temp image file must be cleaned up by RAII"
    );

    // 4. Corrupted media returns None gracefully and removes temporary file.
    let corrupt_media = TemporaryMedia {
        bytes: b"not-a-valid-mp4-stream".to_vec(),
        mime_type: "video/mp4".to_string(),
    };
    assert_eq!(
        extractor
            .extract_cover_image(&corrupt_media, Some(1.0))
            .await,
        None
    );
    assert_eq!(
        count_work_files(),
        0,
        "temp file must be cleaned up even on ffmpeg failure"
    );

    // 5. Missing ffmpeg binary returns None gracefully and removes temporary file.
    let missing_bin_extractor = FfmpegThumbnailExtractor::with_binary_and_timeout(
        "nonexistent-ffmpeg-binary-xyz",
        Duration::from_secs(2),
    )
    .with_temp_dir(extract_tmp_dir.clone());
    assert_eq!(
        missing_bin_extractor
            .extract_cover_image(&video_media, Some(0.5))
            .await,
        None
    );
    assert_eq!(
        count_work_files(),
        0,
        "temp file must be cleaned up when ffmpeg spawn fails"
    );

    // 6. Sub-second short clip (0.4s) with out-of-range hint (99.0s) falls back past 1.0s to 0.0s.
    let short_video_path = test_dir.join("short_reel.mp4");
    let short_gen = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=360x640:rate=10:duration=0.4",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "mpeg4",
        ])
        .arg(&short_video_path)
        .status()
        .expect("run ffmpeg to generate 0.4s clip");
    assert!(short_gen.success());
    let short_media = TemporaryMedia {
        bytes: std::fs::read(&short_video_path).expect("read short clip"),
        mime_type: "video/mp4".to_string(),
    };
    let short_thumb = extractor
        .extract_cover_image(&short_media, Some(99.0))
        .await
        .expect("sub-second video must succeed via 0.0s final fallback");
    assert!(short_thumb.starts_with("data:image/jpeg;base64,"));
    assert!(magician_backend::domain::validate_cover_image(&short_thumb).is_ok());
    assert_eq!(count_work_files(), 0);

    // 7. Extreme tall (720x5000) and thin (1000x1) images succeed within bounds.
    let tall_path = test_dir.join("tall.png");
    assert!(std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=720x5000:rate=1:duration=1",
            "-frames:v",
            "1",
        ])
        .arg(&tall_path)
        .status()
        .expect("generate tall png")
        .success());
    let tall_thumb = extractor
        .extract_cover_image(
            &TemporaryMedia {
                bytes: std::fs::read(&tall_path).unwrap(),
                mime_type: "image/png".to_string(),
            },
            None,
        )
        .await
        .expect("tall 720x5000 image must be resized within height limit");
    assert!(magician_backend::domain::validate_cover_image(&tall_thumb).is_ok());

    let thin_path = test_dir.join("thin.png");
    assert!(std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1000x2:rate=1:duration=1",
            "-vf",
            "format=rgb24,crop=1000:1:0:0",
            "-frames:v",
            "1",
        ])
        .arg(&thin_path)
        .status()
        .expect("generate thin png")
        .success());
    let thin_thumb = extractor
        .extract_cover_image(
            &TemporaryMedia {
                bytes: std::fs::read(&thin_path).unwrap(),
                mime_type: "image/png".to_string(),
            },
            None,
        )
        .await
        .expect("thin 1000x1 image must not fail with zero height");
    assert!(magician_backend::domain::validate_cover_image(&thin_thumb).is_ok());
    assert_eq!(count_work_files(), 0);

    // 8. High-entropy 720x1280 image triggers 480px recompression fallback when primary > MAX_COVER_IMAGE_LEN.
    let noisy_path = test_dir.join("noisy_720x1280.png");
    assert!(std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "nullsrc=s=720x1280:d=1",
            "-vf",
            "geq=random(1)*255:random(2)*255:random(3)*255",
            "-frames:v",
            "1",
        ])
        .arg(&noisy_path)
        .status()
        .expect("generate high-entropy noisy png")
        .success());
    // Confirm the primary 720px -q:v 5 encoding actually exceeds MAX_COVER_IMAGE_LEN so the recompression branch is exercised.
    let primary_probe = std::process::Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-i",
        ])
        .arg(&noisy_path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale='min(720,iw)':'min(1280,ih)':force_original_aspect_ratio=decrease,format=yuvj420p",
            "-q:v",
            "5",
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "pipe:1",
        ])
        .output()
        .expect("probe primary jpeg size");
    assert!(primary_probe.status.success());
    let primary_data_url_len =
        "data:image/jpeg;base64,".len() + BASE64_STANDARD.encode(&primary_probe.stdout).len();
    assert!(
        primary_data_url_len > magician_backend::domain::MAX_COVER_IMAGE_LEN,
        "expected noisy test image primary data URL ({primary_data_url_len}) to exceed MAX_COVER_IMAGE_LEN"
    );
    let recompressed_thumb = extractor
        .extract_cover_image(
            &TemporaryMedia {
                bytes: std::fs::read(&noisy_path).unwrap(),
                mime_type: "image/png".to_string(),
            },
            None,
        )
        .await
        .expect("oversized primary JPEG must succeed after 480px recompression");
    assert!(recompressed_thumb.len() <= magician_backend::domain::MAX_COVER_IMAGE_LEN);
    assert!(magician_backend::domain::validate_cover_image(&recompressed_thumb).is_ok());
    assert_eq!(count_work_files(), 0);

    // 9. Unsupported / disallowed MIME types and empty payloads return None without leaving files.
    for bad_mime in [
        "image/svg+xml",
        "image/svg",
        "application/octet-stream",
        "application/pdf",
        "text/plain",
    ] {
        let rejected = extractor
            .extract_cover_image(
                &TemporaryMedia {
                    bytes: b"<svg xmlns='http://www.w3.org/2000/svg'></svg>".to_vec(),
                    mime_type: bad_mime.to_string(),
                },
                None,
            )
            .await;
        assert_eq!(rejected, None, "MIME {bad_mime} must be rejected");
    }
    assert_eq!(
        extractor
            .extract_cover_image(
                &TemporaryMedia {
                    bytes: Vec::new(),
                    mime_type: "image/jpeg".to_string(),
                },
                None,
            )
            .await,
        None
    );
    assert_eq!(count_work_files(), 0);

    // 10. Unix-only: verify 0600 temp file mode and immediate timeout abort without 3x retry amplification.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mode_log = test_dir.join("seen_mode.txt");
        let mode_script = test_dir.join("probe_mode.sh");
        std::fs::write(
            &mode_script,
            format!(
                "#!/bin/sh\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"-i\" ]; then\n    (stat -c '%a' \"$2\" 2>/dev/null || stat -f '%Lp' \"$2\") > \"{}\"\n    exit 1\n  fi\n  shift\ndone\nexit 1\n",
                mode_log.display()
            ),
        )
        .expect("write mode probe script");
        std::fs::set_permissions(&mode_script, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mode_extractor = FfmpegThumbnailExtractor::with_binary_and_timeout(
            mode_script.to_string_lossy().to_string(),
            Duration::from_secs(2),
        )
        .with_temp_dir(extract_tmp_dir.clone());
        let _ = mode_extractor
            .extract_cover_image(
                &TemporaryMedia {
                    bytes: b"probe".to_vec(),
                    mime_type: "image/jpeg".to_string(),
                },
                None,
            )
            .await;
        let recorded_mode = std::fs::read_to_string(&mode_log)
            .expect("mode probe script should record temp file mode");
        assert_eq!(recorded_mode.trim(), "600");
        assert_eq!(count_work_files(), 0);

        let count_log = test_dir.join("timeout_invocations.txt");
        let slow_script = test_dir.join("slow_ffmpeg.sh");
        std::fs::write(
            &slow_script,
            format!(
                "#!/bin/sh\necho x >> \"{}\"\nexec sleep 5\n",
                count_log.display()
            ),
        )
        .expect("write slow script");
        std::fs::set_permissions(&slow_script, std::fs::Permissions::from_mode(0o700)).unwrap();

        let timeout_extractor = FfmpegThumbnailExtractor::with_binary_and_timeout(
            slow_script.to_string_lossy().to_string(),
            Duration::from_millis(150),
        )
        .with_temp_dir(extract_tmp_dir.clone());
        let res = timeout_extractor
            .extract_cover_image(&video_media, Some(12.5))
            .await;
        assert_eq!(res, None);
        let invocations = std::fs::read_to_string(&count_log)
            .expect("slow script should have been invoked once")
            .lines()
            .count();
        assert_eq!(
            invocations, 1,
            "timeout must abort immediately instead of retrying all 3 seek candidates"
        );
        assert_eq!(
            count_work_files(),
            0,
            "temp file must be cleaned up by RAII on timeout"
        );
    }
}

#[tokio::test]
async fn instagram_webhook_stage2_persists_auto_thumbnail_instead_of_cdn_url() {
    let (app, repo, dispatcher) = make_test_app();

    let payload = json!({
        "object": "instagram",
        "entry": [{
            "messaging": [{
                "sender": { "id": "ig_sender_auto_thumb" },
                "message": {
                    "mid": "m_auto_thumb_1",
                    "text": "絶品カルボナーラ",
                    "attachments": [{
                        "type": "ig_reel",
                        "payload": {
                            "url": "https://scontent.cdninstagram.com/v/reel_carbonara.mp4",
                            "permalink": "https://www.instagram.com/reel/CARBONARA1/"
                        }
                    }]
                }
            }]
        }]
    });
    let raw_bytes = serde_json::to_vec(&payload).unwrap();
    let sig = sign_body("test-app-secret", &raw_bytes);

    let resp = app
        .oneshot(
            Request::post("/api/webhook/instagram")
                .header("content-type", "application/json")
                .header("x-hub-signature-256", &sig)
                .body(Body::from(raw_bytes))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Before Stage 2 runs, raw CDN URL must never be saved into cover_image.
    let list = repo
        .list("default", &RecipeFilter::default())
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].cover_image, None);

    let job = dispatcher.jobs.lock().unwrap().pop().unwrap();
    let mut stage2 = sample_extracted("完成カルボナーラ", false);
    stage2.cover_timestamp_seconds = Some(8.5);
    let expected_jpeg = format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0carbonara-frame")
    );
    let extractor = Arc::new(MockThumbnailExtractor::returning(Some(
        expected_jpeg.clone(),
    )));
    let pipeline = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("仮カルボナーラ", false))),
            Some(Ok(stage2)),
        )),
        Arc::new(MockMediaFetcher::ok(vec![0, 0, 0, 24], "video/mp4")),
        extractor.clone(),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    );
    pipeline.execute(job).await;

    let final_recipe = repo.get("default", list[0].id).await.unwrap().unwrap();
    assert_eq!(final_recipe.status, RecipeStatus::Ready);
    assert_eq!(
        final_recipe.cover_image.as_deref(),
        Some(expected_jpeg.as_str())
    );
    let serialized = serde_json::to_string(&final_recipe).unwrap();
    assert!(!serialized.contains("scontent.cdninstagram.com"));
    assert_eq!(*extractor.seen_hints.lock().unwrap(), vec![Some(8.5)]);
}

#[tokio::test]
async fn repository_update_extraction_rejects_invalid_cover_image_and_draft_skips_timestamp() {
    // 1. ExtractedRecipe omits cover_timestamp_seconds during serialization (Stage 1 draft -> Stage 2 prompt).
    let mut draft = sample_extracted("下書き", false);
    draft.cover_timestamp_seconds = Some(15.0);
    let draft_json = serde_json::to_string(&draft).unwrap();
    assert!(
        !draft_json.contains("cover_timestamp_seconds"),
        "cover_timestamp_seconds must not be serialized into Stage 2 draft prompt: {draft_json}"
    );

    // 2. Repository rejects invalid cover_image passed directly to update_extraction.
    let repo = InMemoryRecipeRepository::new();
    let created = repo
        .create(Recipe::new_processing("alice", "検証", None, None))
        .await
        .unwrap();
    let err = repo
        .update_extraction(
            "alice",
            created.id,
            sample_extracted("更新", false),
            Some("javascript:alert(1)".to_string()),
            RecipeStatus::Ready,
        )
        .await
        .expect_err("invalid cover_image must fail validation");
    assert!(matches!(
        err,
        RepoError::Validation(magician_backend::domain::ValidationError::InvalidCoverImage)
    ));
}

// ---------------------------------------------------------------------------
// 9. Ingress deduplication tests (URL normalization, content ID, fallback,
//    cross-channel, failed retry, owner isolation, DM reply, CORS, Postgres)
// ---------------------------------------------------------------------------

#[test]
fn dedup_url_normalization_and_content_id_extraction() {
    use magician_backend::dedup::{
        compute_caption_fingerprint, compute_image_fingerprint, extract_instagram_content_id,
        normalize_source_url, MIN_CAPTION_FINGERPRINT_CHARS,
    };

    // Instagram URL variants canonicalize to the same shortcode URL, preserving case.
    let expected = Some("https://www.instagram.com/p/AbCd_123-Xy/".to_string());
    for raw in [
        "https://www.instagram.com/p/AbCd_123-Xy/",
        "https://instagram.com/reel/AbCd_123-Xy?igsh=MzRlODBiNWFlZA==",
        "http://m.instagram.com/reels/AbCd_123-Xy/?utm_source=ig_web_copy_link&utm_medium=share",
        "https://instagr.am/tv/AbCd_123-Xy#section",
        "https://www.instagram.com/chef_taro/reel/AbCd_123-Xy/?igsh=abc&utm_campaign=test",
        "https://www.instagram.com/chef_taro/p/AbCd_123-Xy",
    ] {
        assert_eq!(normalize_source_url(raw), expected, "failed for {raw}");
    }

    // Shortcode case sensitivity must be preserved.
    assert_ne!(
        normalize_source_url("https://www.instagram.com/reel/AbCd123/"),
        normalize_source_url("https://www.instagram.com/reel/abcd123/"),
    );

    // Reserved segments like `/share/reel/<token>` are not misclassified as `/<username>/reel/<shortcode>`.
    assert_ne!(
        normalize_source_url("https://www.instagram.com/share/reel/Token123/"),
        Some("https://www.instagram.com/p/Token123/".to_string()),
    );

    // Ephemeral Instagram/Meta CDN URLs must never be used as URL dedup keys.
    for cdn_url in [
        "https://scontent-nrt1-1.cdninstagram.com/v/t51.2885-15/123.jpg?oh=abc&oe=def",
        "https://video.xx.fbcdn.net/v/t42.1790-2/clip.mp4?_nc_cat=1",
        "https://lookaside.fbsbx.com/ig_messaging_cdn/?asset_id=999",
    ] {
        assert_eq!(
            normalize_source_url(cdn_url),
            None,
            "CDN URL must be ignored: {cdn_url}"
        );
    }

    // General URL normalization: lowercase scheme/host, strip fragment, normalize trailing slash,
    // remove tracking params, and sort remaining query params.
    assert_eq!(
        normalize_source_url(
            "HTTPS://Example.COM/recipes/curry/?utm_source=ig&b=2&fbclid=xyz&a=1&si=foo#top"
        ),
        Some("https://example.com/recipes/curry?a=1&b=2".to_string()),
    );
    assert_eq!(
        normalize_source_url("https://example.com/recipes/curry?a=1&b=2&gclid=999"),
        Some("https://example.com/recipes/curry?a=1&b=2".to_string()),
    );

    // Content ID extraction handles both string and numeric JSON values with reel priority.
    assert_eq!(
        extract_instagram_content_id(Some(&json!("123456")), None),
        Some("ig:reel:123456".to_string())
    );
    assert_eq!(
        extract_instagram_content_id(Some(&json!(123456_u64)), None),
        Some("ig:reel:123456".to_string())
    );
    assert_eq!(
        extract_instagram_content_id(None, Some(&json!(987654_u64))),
        Some("ig:post:987654".to_string())
    );
    assert_eq!(
        extract_instagram_content_id(Some(&json!("111")), Some(&json!("222"))),
        Some("ig:reel:111".to_string())
    );
    assert_eq!(
        extract_instagram_content_id(Some(&json!("   ")), Some(&json!("222"))),
        Some("ig:post:222".to_string())
    );
    assert_eq!(
        extract_instagram_content_id(Some(&json!(true)), Some(&json!(null))),
        None
    );

    // Caption fingerprint normalizes whitespace/newlines and skips short captions.
    let short = "唐揚げの作り方";
    assert!(short.chars().count() < MIN_CAPTION_FINGERPRINT_CHARS);
    assert_eq!(compute_caption_fingerprint(None, short), None);

    let fp1 = compute_caption_fingerprint(
        Some("@Chef_Taro"),
        "鶏もも肉300gに醤油大さじ2・みりん大さじ2・酒大さじ2を揉み込んで\nカリッと揚げる定番唐揚げレシピ",
    )
    .expect("long caption should produce fingerprint");
    let fp2 = compute_caption_fingerprint(
        Some("chef_taro"),
        "  鶏もも肉300gに醤油大さじ2・みりん大さじ2・酒大さじ2を揉み込んで   カリッと揚げる定番唐揚げレシピ  ",
    )
    .expect("whitespace-variant caption should produce fingerprint");
    assert_eq!(fp1, fp2);
    assert!(fp1.starts_with("caption:"));

    // Image fingerprint hashes raw bytes deterministically.
    let img_fp = compute_image_fingerprint(b"\xff\xd8\xff\xe0test-image").unwrap();
    assert!(img_fp.starts_with("image:"));
    assert_eq!(
        img_fp,
        compute_image_fingerprint(b"\xff\xd8\xff\xe0test-image").unwrap()
    );
    assert_ne!(
        img_fp,
        compute_image_fingerprint(b"\xff\xd8\xff\xe0other-image").unwrap()
    );
}

#[tokio::test]
async fn webhook_dedup_by_content_id_url_cross_channel_and_dm_reply() {
    let messenger = Arc::new(RecordingMessenger::default());
    let (app, repo, dispatcher, messenger) = make_test_app_with_messenger(messenger);

    // 1. First webhook: reel with numeric reel_video_id + permalink + CDN URL.
    let p1 = json!({
        "object": "instagram",
        "entry": [{
            "messaging": [{
                "sender": { "id": "ig_user_1" },
                "message": {
                    "mid": "m_first_1",
                    "attachments": [{
                        "type": "ig_reel",
                        "payload": {
                            "url": "https://lookaside.fbsbx.com/ig_messaging_cdn/?asset_id=111&sig=aaa",
                            "permalink": "https://www.instagram.com/reel/AbC123XyZ/?igsh=first",
                            "title": "極上バターチキンカレー",
                            "reel_video_id": 777888999_u64
                        }
                    }]
                }
            }]
        }]
    });
    let raw1 = serde_json::to_vec(&p1).unwrap();
    let resp1 = app
        .clone()
        .oneshot(
            Request::post("/api/webhook/instagram")
                .header("content-type", "application/json")
                .header("x-hub-signature-256", sign_body("test-app-secret", &raw1))
                .body(Body::from(raw1))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    assert_eq!(
        read_json(resp1).await,
        json!({ "status": "accepted", "queued": 1 })
    );
    assert_eq!(dispatcher.jobs.lock().unwrap().len(), 1);
    let first_id = dispatcher.jobs.lock().unwrap()[0].recipe_id;

    // 2. Same mid redelivery -> silently skipped, NO duplicate DM reply.
    let raw1_again = serde_json::to_vec(&p1).unwrap();
    let resp_mid_dup = app
        .clone()
        .oneshot(
            Request::post("/api/webhook/instagram")
                .header("content-type", "application/json")
                .header(
                    "x-hub-signature-256",
                    sign_body("test-app-secret", &raw1_again),
                )
                .body(Body::from(raw1_again))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_mid_dup.status(), StatusCode::OK);
    assert_eq!(
        read_json(resp_mid_dup).await,
        json!({ "status": "accepted", "queued": 0 })
    );
    assert!(messenger.duplicate_replies.lock().unwrap().is_empty());

    // 3. Different mid, string reel_video_id + different CDN URL (no permalink) -> blocked by content_id + DM reply sent.
    let p2 = json!({
        "object": "instagram",
        "entry": [{
            "messaging": [{
                "sender": { "id": "ig_user_1" },
                "message": {
                    "mid": "m_second_2",
                    "attachments": [{
                        "type": "ig_reel",
                        "payload": {
                            "url": "https://lookaside.fbsbx.com/ig_messaging_cdn/?asset_id=222&sig=bbb",
                            "title": "極上バターチキンカレー",
                            "reel_video_id": "777888999"
                        }
                    }]
                }
            }]
        }]
    });
    let raw2 = serde_json::to_vec(&p2).unwrap();
    let resp2 = app
        .clone()
        .oneshot(
            Request::post("/api/webhook/instagram")
                .header("content-type", "application/json")
                .header("x-hub-signature-256", sign_body("test-app-secret", &raw2))
                .body(Body::from(raw2))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    assert_eq!(
        read_json(resp2).await,
        json!({ "status": "accepted", "queued": 0, "skipped_duplicates": 1 })
    );
    assert_eq!(dispatcher.jobs.lock().unwrap().len(), 1);
    {
        let dup_replies = messenger.duplicate_replies.lock().unwrap();
        assert_eq!(dup_replies.len(), 1);
        assert_eq!(dup_replies[0].0, "ig_user_1");
        assert_eq!(dup_replies[0].1, "極上バターチキンカレー");
        assert_eq!(
            dup_replies[0].2,
            format!("http://localhost:5173/#/recipes/{first_id}")
        );
    }

    // 4. Cross-channel: plain text DM with only `/p/` URL variant (no reel_video_id) -> blocked by normalized_source_url.
    let p3 = json!({
        "object": "instagram",
        "entry": [{
            "messaging": [{
                "sender": { "id": "ig_user_1" },
                "message": {
                    "mid": "m_third_3",
                    "text": "これまた作ろう https://instagram.com/p/AbC123XyZ?utm_source=ig_web_copy_link"
                }
            }]
        }]
    });
    let raw3 = serde_json::to_vec(&p3).unwrap();
    let resp3 = app
        .clone()
        .oneshot(
            Request::post("/api/webhook/instagram")
                .header("content-type", "application/json")
                .header("x-hub-signature-256", sign_body("test-app-secret", &raw3))
                .body(Body::from(raw3))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp3.status(), StatusCode::OK);
    assert_eq!(
        read_json(resp3).await,
        json!({ "status": "accepted", "queued": 0, "skipped_duplicates": 1 })
    );
    assert_eq!(dispatcher.jobs.lock().unwrap().len(), 1);
    assert_eq!(messenger.duplicate_replies.lock().unwrap().len(), 2);

    // 5. Cross-channel manual Web ingest with same shortcode URL -> 200 OK + X-Recipe-Duplicate: true, no job dispatched.
    let resp_web = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "source_url": "https://m.instagram.com/chef_x/reels/AbC123XyZ/?igsh=zzz"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_web.status(), StatusCode::OK);
    assert_eq!(
        resp_web
            .headers()
            .get("x-recipe-duplicate")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    let body_web = read_json(resp_web).await;
    assert_eq!(body_web["id"], first_id.to_string());
    // Internal dedup fields must never be exposed in API responses.
    assert!(body_web.get("source_content_id").is_none());
    assert!(body_web.get("normalized_source_url").is_none());
    assert!(body_web.get("source_fingerprint").is_none());
    assert_eq!(dispatcher.jobs.lock().unwrap().len(), 1);
    assert_eq!(
        repo.list("default", &RecipeFilter::default())
            .await
            .unwrap()
            .len(),
        1
    );

    // 6. Post with `ig_post_media_id` (numeric/string) also deduplicates.
    let post1 = json!({
        "object": "instagram",
        "entry": [{
            "messaging": [{
                "sender": { "id": "ig_user_1" },
                "message": {
                    "mid": "m_post_1",
                    "attachments": [{
                        "type": "ig_post",
                        "payload": {
                            "url": "https://scontent.cdninstagram.com/v/photo1.jpg?oh=1",
                            "title": "角煮レシピ",
                            "ig_post_media_id": 555000111_u64
                        }
                    }]
                }
            }]
        }]
    });
    let raw_post1 = serde_json::to_vec(&post1).unwrap();
    let r_p1 = app
        .clone()
        .oneshot(
            Request::post("/api/webhook/instagram")
                .header("content-type", "application/json")
                .header(
                    "x-hub-signature-256",
                    sign_body("test-app-secret", &raw_post1),
                )
                .body(Body::from(raw_post1))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_p1.status(), StatusCode::OK);
    assert_eq!(
        read_json(r_p1).await,
        json!({ "status": "accepted", "queued": 1 })
    );

    let post2 = json!({
        "object": "instagram",
        "entry": [{
            "messaging": [{
                "sender": { "id": "ig_user_1" },
                "message": {
                    "mid": "m_post_2",
                    "attachments": [{
                        "type": "ig_post",
                        "payload": {
                            "url": "https://scontent.cdninstagram.com/v/photo2.jpg?oh=2",
                            "title": "角煮レシピ",
                            "ig_post_media_id": "555000111"
                        }
                    }]
                }
            }]
        }]
    });
    let raw_post2 = serde_json::to_vec(&post2).unwrap();
    let r_p2 = app
        .oneshot(
            Request::post("/api/webhook/instagram")
                .header("content-type", "application/json")
                .header(
                    "x-hub-signature-256",
                    sign_body("test-app-secret", &raw_post2),
                )
                .body(Body::from(raw_post2))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_p2.status(), StatusCode::OK);
    assert_eq!(
        read_json(r_p2).await,
        json!({ "status": "accepted", "queued": 0, "skipped_duplicates": 1 })
    );
    assert_eq!(dispatcher.jobs.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn webhook_duplicate_dm_failure_still_returns_200_ok() {
    let messenger = Arc::new(RecordingMessenger {
        fail_duplicate: true,
        ..RecordingMessenger::default()
    });
    let (app, _, dispatcher, messenger) = make_test_app_with_messenger(messenger);

    for (idx, mid) in ["m_dm_err_1", "m_dm_err_2"].iter().enumerate() {
        let payload = json!({
            "object": "instagram",
            "entry": [{
                "messaging": [{
                    "sender": { "id": "ig_user_err" },
                    "message": {
                        "mid": mid,
                        "text": "https://www.instagram.com/reel/DMERR123/"
                    }
                }]
            }]
        });
        let raw = serde_json::to_vec(&payload).unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::post("/api/webhook/instagram")
                    .header("content-type", "application/json")
                    .header("x-hub-signature-256", sign_body("test-app-secret", &raw))
                    .body(Body::from(raw))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        if idx == 0 {
            assert_eq!(
                read_json(resp).await,
                json!({ "status": "accepted", "queued": 1 })
            );
        } else {
            assert_eq!(
                read_json(resp).await,
                json!({ "status": "accepted", "queued": 0, "skipped_duplicates": 1 })
            );
        }
    }
    assert_eq!(dispatcher.jobs.lock().unwrap().len(), 1);
    assert_eq!(messenger.duplicate_replies.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn manual_ingest_dedup_caption_image_failed_retry_owner_isolation_legacy_and_cors() {
    let (app, repo, dispatcher) = make_test_app();

    // 1. CORS exposes X-Recipe-Duplicate header.
    let cors_resp = app
        .clone()
        .oneshot(
            Request::get("/healthz")
                .header("origin", "http://localhost:5173")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let exposed = cors_resp
        .headers()
        .get("access-control-expose-headers")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        exposed.contains("x-recipe-duplicate"),
        "expected x-recipe-duplicate in access-control-expose-headers, got: {exposed}"
    );

    // 2. Long caption fallback dedup absorbs whitespace/newline variations.
    let cap_a = "鶏もも肉300g・醤油大さじ2・みりん大さじ2・酒大さじ2で漬け込んで焼く照り焼きチキン";
    let cap_b =
        "  鶏もも肉300g・醤油大さじ2・みりん大さじ2・酒大さじ2で漬け込んで焼く照り焼きチキン \n ";
    let resp_cap1 = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("content-type", "application/json")
                .header("x-owner-id", "alice")
                .body(Body::from(
                    json!({ "caption": cap_a, "source_author": "@ChefA" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_cap1.status(), StatusCode::ACCEPTED);
    assert!(resp_cap1.headers().get("x-recipe-duplicate").is_none());
    let cap1_body = read_json(resp_cap1).await;
    let cap1_id = cap1_body["id"].as_str().unwrap().to_string();

    let resp_cap2 = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("content-type", "application/json")
                .header("x-owner-id", "alice")
                .body(Body::from(
                    json!({ "caption": cap_b, "source_author": "chefa" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_cap2.status(), StatusCode::OK);
    assert_eq!(
        resp_cap2
            .headers()
            .get("x-recipe-duplicate")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    assert_eq!(read_json(resp_cap2).await["id"], cap1_id);

    // 3. Different owner_id is NOT blocked by alice's recipe.
    let resp_bob = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("content-type", "application/json")
                .header("x-owner-id", "bob")
                .body(Body::from(
                    json!({ "caption": cap_a, "source_author": "@ChefA" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_bob.status(), StatusCode::ACCEPTED);
    assert_ne!(read_json(resp_bob).await["id"], cap1_id);

    // 4. Short caption must NOT falsely trigger deduplication.
    let r_short1 = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("content-type", "application/json")
                .header("x-owner-id", "alice")
                .body(Body::from(json!({ "caption": "唐揚げレシピ" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_short1.status(), StatusCode::ACCEPTED);
    let r_short2 = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("content-type", "application/json")
                .header("x-owner-id", "alice")
                .body(Body::from(json!({ "caption": "唐揚げレシピ" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_short2.status(), StatusCode::ACCEPTED);

    // 5. Image-only manual ingest deduplicates by decoded image bytes SHA-256.
    let img_b64 = BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0dummy-jpeg-bytes-12345");
    let r_img1 = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("content-type", "application/json")
                .header("x-owner-id", "alice")
                .body(Body::from(
                    json!({ "image_base64": img_b64, "image_mime_type": "image/jpeg" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_img1.status(), StatusCode::ACCEPTED);
    let img1_id = read_json(r_img1).await["id"].as_str().unwrap().to_string();

    // Same bytes wrapped in a data URL with whitespace must still deduplicate.
    let r_img2 = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("content-type", "application/json")
                .header("x-owner-id", "alice")
                .body(Body::from(
                    json!({ "image_base64": format!("data:image/jpeg;base64,{img_b64}") })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_img2.status(), StatusCode::OK);
    assert_eq!(
        r_img2
            .headers()
            .get("x-recipe-duplicate")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    assert_eq!(read_json(r_img2).await["id"], img1_id);

    // 6. Failed recipe does NOT block retry!
    let failed_url = "https://www.instagram.com/reel/RETRY999/";
    let r_fail1 = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("content-type", "application/json")
                .header("x-owner-id", "alice")
                .body(Body::from(json!({ "source_url": failed_url }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_fail1.status(), StatusCode::ACCEPTED);
    let fail1_id = Uuid::parse_str(read_json(r_fail1).await["id"].as_str().unwrap()).unwrap();
    repo.mark_failed("alice", fail1_id, "Gemini timeout".to_string())
        .await
        .unwrap();

    let r_retry = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("content-type", "application/json")
                .header("x-owner-id", "alice")
                .body(Body::from(
                    json!({ "source_url": "https://instagram.com/p/RETRY999?igsh=retry" })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_retry.status(), StatusCode::ACCEPTED);
    let retry_id = read_json(r_retry).await["id"].as_str().unwrap().to_string();
    assert_ne!(retry_id, fail1_id.to_string());

    // 7. Legacy record (new dedup columns NULL, only raw source_url populated) still blocks duplicates.
    let mut legacy = Recipe::new_processing(
        "alice",
        "レガシー登録レシピ",
        Some("https://www.instagram.com/reel/LEGACY777/?igsh=oldtoken".to_string()),
        None,
    );
    legacy.status = RecipeStatus::Ready;
    // Intentionally leave source_content_id / normalized_source_url / source_fingerprint as None.
    let legacy = repo.create(legacy).await.unwrap();

    let r_legacy_dup = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("content-type", "application/json")
                .header("x-owner-id", "alice")
                .body(Body::from(
                    json!({ "source_url": "https://m.instagram.com/p/LEGACY777/" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_legacy_dup.status(), StatusCode::OK);
    assert_eq!(
        r_legacy_dup
            .headers()
            .get("x-recipe-duplicate")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    assert_eq!(read_json(r_legacy_dup).await["id"], legacy.id.to_string());

    // Total dispatched jobs: cap1 (1) + bob (1) + short1 (1) + short2 (1) + img1 (1) + fail1 (1) + retry (1) = 7.
    assert_eq!(dispatcher.jobs.lock().unwrap().len(), 7);
}

#[tokio::test]
async fn postgres_dedup_constraints_concurrency_failed_retry_and_legacy_fallback_if_configured() {
    let Ok(database_url) = std::env::var("TEST_DATABASE_URL") else {
        return;
    };
    let database_url = database_url.trim();
    if database_url.is_empty() {
        return;
    }

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(10)
        .acquire_timeout(Duration::from_secs(10))
        .connect(database_url)
        .await
        .expect("failed to connect to TEST_DATABASE_URL");

    let pg_repo = Arc::new(magician_backend::repository::PgRecipeRepository::new(
        pool.clone(),
    ));
    pg_repo
        .run_migrations()
        .await
        .expect("failed to run migrations against TEST_DATABASE_URL");

    let owner_a = format!("pg-dedup-a-{}", Uuid::new_v4());
    let owner_b = format!("pg-dedup-b-{}", Uuid::new_v4());

    // 1. Partial unique indexes enforce uniqueness for active recipes and exclude failed recipes.
    let keys = magician_backend::dedup::SourceDedupKeys {
        source_content_id: Some("ig:reel:pg_9001".to_string()),
        normalized_source_url: Some("https://www.instagram.com/p/PG9001/".to_string()),
        source_fingerprint: None,
    };
    let r1 = pg_repo
        .create(
            Recipe::new_processing(
                &owner_a,
                "PG重複検証1",
                Some("https://www.instagram.com/reel/PG9001/".to_string()),
                None,
            )
            .with_dedup_keys(keys.clone()),
        )
        .await
        .expect("initial create should succeed");

    // Direct duplicate insert hits DB partial unique constraint -> RepoError::DuplicateRecipe.
    let dup_insert = pg_repo
        .create(
            Recipe::new_processing(
                &owner_a,
                "PG重複検証2",
                Some("https://www.instagram.com/reel/PG9001/".to_string()),
                None,
            )
            .with_dedup_keys(keys.clone()),
        )
        .await;
    assert!(
        matches!(dup_insert, Err(RepoError::DuplicateRecipe)),
        "expected DuplicateRecipe, got {dup_insert:?}"
    );

    // Different owner can insert the exact same dedup keys.
    let r_other = pg_repo
        .create(
            Recipe::new_processing(
                &owner_b,
                "別オーナーPG",
                Some("https://www.instagram.com/reel/PG9001/".to_string()),
                None,
            )
            .with_dedup_keys(keys.clone()),
        )
        .await
        .expect("different owner must not be blocked");

    // Marking owner_a's recipe as failed allows retrying the same content_id & URL.
    pg_repo
        .mark_failed(&owner_a, r1.id, "upstream error".to_string())
        .await
        .unwrap();
    let r1_retry = pg_repo
        .create(
            Recipe::new_processing(
                &owner_a,
                "PG再送成功",
                Some("https://www.instagram.com/reel/PG9001/".to_string()),
                None,
            )
            .with_dedup_keys(keys.clone()),
        )
        .await
        .expect("retry after failed must succeed under partial unique index");
    assert_ne!(r1_retry.id, r1.id);

    // 2. Legacy pre-migration row (new columns NULL, raw source_url populated) is matched via fallback.
    let legacy_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO recipes (id, owner_id, title, source_url, status) VALUES ($1, $2, $3, $4, 'ready')",
    )
    .bind(legacy_id)
    .bind(&owner_a)
    .bind("既存レガシー行")
    .bind("https://www.instagram.com/reel/LegacyPgCase/?igsh=legacy")
    .execute(&pool)
    .await
    .expect("insert legacy row");

    let legacy_lookup = pg_repo
        .find_active_duplicate(
            &owner_a,
            &magician_backend::dedup::SourceDedupKeys {
                source_content_id: None,
                normalized_source_url: Some(
                    "https://www.instagram.com/p/LegacyPgCase/".to_string(),
                ),
                source_fingerprint: None,
            },
        )
        .await
        .expect("legacy lookup must succeed");
    assert_eq!(legacy_lookup.as_ref().map(|r| r.id), Some(legacy_id));

    // 3. Concurrent duplicate ingest requests against real Postgres create only 1 row and dispatch 1 job.
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let app = build_router(AppState {
        repo: pg_repo.clone(),
        dispatcher: dispatcher.clone(),
        messenger: Arc::new(RecordingMessenger::default()),
        config: Arc::new(AppConfig {
            default_owner_id: owner_a.clone(),
            ..AppConfig::default()
        }),
    });

    let race_url = format!(
        "https://www.instagram.com/reel/Race{}/",
        Uuid::new_v4().simple()
    );
    let mut handles = Vec::new();
    for _ in 0..5 {
        let app_clone = app.clone();
        let owner_clone = owner_a.clone();
        let url_clone = race_url.clone();
        handles.push(tokio::spawn(async move {
            let resp = app_clone
                .oneshot(
                    Request::post("/api/recipes/ingest")
                        .header("content-type", "application/json")
                        .header("x-owner-id", owner_clone)
                        .body(Body::from(json!({ "source_url": url_clone }).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status();
            let is_dup = resp
                .headers()
                .get("x-recipe-duplicate")
                .and_then(|v| v.to_str().ok())
                == Some("true");
            let body = read_json(resp).await;
            (status, is_dup, body["id"].as_str().unwrap().to_string())
        }));
    }

    let mut accepted_count = 0;
    let mut duplicate_count = 0;
    let mut returned_ids = Vec::new();
    for h in handles {
        let (status, is_dup, id) = h.await.unwrap();
        if status == StatusCode::ACCEPTED {
            assert!(!is_dup);
            accepted_count += 1;
        } else {
            assert_eq!(status, StatusCode::OK);
            assert!(is_dup);
            duplicate_count += 1;
        }
        returned_ids.push(id);
    }
    assert_eq!(
        accepted_count, 1,
        "exactly one concurrent request should create the recipe"
    );
    assert_eq!(
        duplicate_count, 4,
        "remaining concurrent requests should return 200 duplicate"
    );
    assert!(
        returned_ids.iter().all(|id| id == &returned_ids[0]),
        "all concurrent requests must converge on the same recipe id: {returned_ids:?}"
    );
    assert_eq!(dispatcher.jobs.lock().unwrap().len(), 1);

    // Clean up test rows.
    let race_id = Uuid::parse_str(&returned_ids[0]).unwrap();
    for (owner, id) in [
        (&owner_a, r1.id),
        (&owner_a, r1_retry.id),
        (&owner_a, legacy_id),
        (&owner_a, race_id),
        (&owner_b, r_other.id),
    ] {
        assert!(pg_repo.delete(owner, id).await.unwrap());
    }

    // 4. source_fingerprint partial unique constraint + concurrent same-mid webhook redelivery race.
    let fp_keys = magician_backend::dedup::SourceDedupKeys {
        source_content_id: None,
        normalized_source_url: None,
        source_fingerprint: Some(format!("caption:{}", Uuid::new_v4().simple())),
    };
    let fp_r1 = pg_repo
        .create(
            Recipe::new_processing(&owner_a, "PG FP 1", None, None)
                .with_dedup_keys(fp_keys.clone()),
        )
        .await
        .expect("initial fingerprint insert should succeed");
    let fp_dup = pg_repo
        .create(Recipe::new_processing(&owner_a, "PG FP 2", None, None).with_dedup_keys(fp_keys))
        .await;
    assert!(matches!(fp_dup, Err(RepoError::DuplicateRecipe)));

    // Concurrent same-mid webhook deliveries against real Postgres must NOT send a duplicate DM.
    let wh_dispatcher = Arc::new(RecordingDispatcher::default());
    let wh_messenger = Arc::new(RecordingMessenger::default());
    let wh_app = build_router(AppState {
        repo: pg_repo.clone(),
        dispatcher: wh_dispatcher.clone(),
        messenger: wh_messenger.clone(),
        config: Arc::new(AppConfig {
            instagram_app_secret: Some("pg-wh-secret".to_string()),
            instagram_owner_id: Some(owner_a.clone()),
            ..AppConfig::default()
        }),
    });
    let same_mid = format!("m_pg_race_{}", Uuid::new_v4().simple());
    let same_sc = format!("PgRace{}", Uuid::new_v4().simple());
    let wh_payload = serde_json::to_vec(&json!({
        "object": "instagram",
        "entry": [{
            "messaging": [{
                "sender": { "id": "ig_pg_race_user" },
                "message": {
                    "mid": same_mid,
                    "attachments": [{
                        "type": "ig_reel",
                        "payload": {
                            "url": "https://lookaside.fbsbx.com/ig_messaging_cdn/pg.mp4",
                            "permalink": format!("https://www.instagram.com/reel/{same_sc}/"),
                            "title": "同時midレース検証",
                            "reel_video_id": format!("99{}", Uuid::new_v4().as_u128() % 1_000_000_000)
                        }
                    }]
                }
            }]
        }]
    }))
    .unwrap();
    let wh_sig = sign_body("pg-wh-secret", &wh_payload);

    let mut wh_handles = Vec::new();
    for _ in 0..5 {
        let app_c = wh_app.clone();
        let body_c = wh_payload.clone();
        let sig_c = wh_sig.clone();
        wh_handles.push(tokio::spawn(async move {
            let resp = app_c
                .oneshot(
                    Request::post("/api/webhook/instagram")
                        .header("content-type", "application/json")
                        .header("x-hub-signature-256", sig_c)
                        .body(Body::from(body_c))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            read_json(resp).await
        }));
    }
    let mut wh_queued_total = 0_u64;
    for h in wh_handles {
        let body = h.await.unwrap();
        wh_queued_total += body["queued"].as_u64().unwrap_or(0);
        assert!(
            body.get("skipped_duplicates").is_none(),
            "same-mid redelivery race must never be counted as content duplicate: {body}"
        );
    }
    assert_eq!(wh_queued_total, 1);
    assert_eq!(wh_dispatcher.jobs.lock().unwrap().len(), 1);
    assert!(
        wh_messenger.duplicate_replies.lock().unwrap().is_empty(),
        "same-mid concurrent race must NEVER send a duplicate DM reply"
    );

    let wh_created_id = wh_dispatcher.jobs.lock().unwrap()[0].recipe_id;
    assert!(pg_repo.delete(&owner_a, fp_r1.id).await.unwrap());
    assert!(pg_repo.delete(&owner_a, wh_created_id).await.unwrap());
}

#[tokio::test]
async fn dedup_edge_cases_audio_urls_zero_ids_reverse_cross_channel_delete_and_meta_dm() {
    use magician_backend::dedup::{extract_instagram_content_id, normalize_source_url};
    use magician_backend::instagram::MetaInstagramMessenger;

    // 1. `/reels/audio/<id>/` must NOT collapse to `/p/audio/`.
    let audio1 = normalize_source_url("https://www.instagram.com/reels/audio/1111111/");
    let audio2 = normalize_source_url("https://www.instagram.com/reels/audio/2222222/");
    assert_ne!(audio1, audio2);
    assert_ne!(
        audio1,
        Some("https://www.instagram.com/p/audio/".to_string())
    );

    // Non-CDN lookalike domain must NOT be falsely dropped as CDN.
    assert_eq!(
        normalize_source_url("https://mycdninstagram.com/recipes/1/"),
        Some("https://mycdninstagram.com/recipes/1".to_string())
    );

    // Zero / negative IDs are rejected.
    assert_eq!(extract_instagram_content_id(Some(&json!(0)), None), None);
    assert_eq!(extract_instagram_content_id(Some(&json!(-5)), None), None);
    assert_eq!(extract_instagram_content_id(Some(&json!("0")), None), None);
    assert_eq!(
        extract_instagram_content_id(Some(&json!("-42")), None),
        None
    );

    // 2. Standalone URL in manual ingest caption + DELETE allows re-ingest + failed legacy row does not block.
    let messenger = Arc::new(RecordingMessenger::default());
    let (app, repo, dispatcher, messenger) = make_test_app_with_messenger(messenger);

    // Seed a failed legacy row (new dedup columns NULL) -> must NOT block new submission.
    let mut failed_legacy = Recipe::new_processing(
        "default",
        "失敗レガシー",
        Some("https://www.instagram.com/reel/FailedLegacy1/?igsh=old".to_string()),
        None,
    );
    failed_legacy.status = RecipeStatus::Failed;
    let _ = repo.create(failed_legacy).await.unwrap();

    // First manual ingest using standalone URL inside `caption` field.
    let r1 = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "caption": "https://www.instagram.com/reel/FailedLegacy1/?utm_source=ig" })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::ACCEPTED);
    let r1_id = read_json(r1).await["id"].as_str().unwrap().to_string();

    // Reverse cross-channel: Instagram Webhook with same URL in a mixed batch (1 duplicate + 1 new).
    let batch_payload = json!({
        "object": "instagram",
        "entry": [{
            "messaging": [
                {
                    "sender": { "id": "ig_cross_user" },
                    "message": {
                        "mid": "m_cross_dup",
                        "text": "https://instagram.com/p/FailedLegacy1/"
                    }
                },
                {
                    "sender": { "id": "ig_cross_user" },
                    "message": {
                        "mid": "m_cross_new",
                        "text": "https://www.instagram.com/reel/BrandNew999/"
                    }
                }
            ]
        }]
    });
    let batch_raw = serde_json::to_vec(&batch_payload).unwrap();
    let r_batch = app
        .clone()
        .oneshot(
            Request::post("/api/webhook/instagram")
                .header("content-type", "application/json")
                .header(
                    "x-hub-signature-256",
                    sign_body("test-app-secret", &batch_raw),
                )
                .body(Body::from(batch_raw))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_batch.status(), StatusCode::OK);
    assert_eq!(
        read_json(r_batch).await,
        json!({ "status": "accepted", "queued": 1, "skipped_duplicates": 1 })
    );
    assert_eq!(messenger.duplicate_replies.lock().unwrap().len(), 1);
    assert_eq!(
        messenger.duplicate_replies.lock().unwrap()[0].2,
        format!("http://localhost:5173/#/recipes/{r1_id}")
    );

    // Webhook retry after failed recipe succeeds with a new mid.
    let new_recipe_id = dispatcher.jobs.lock().unwrap()[1].recipe_id;
    repo.mark_failed("default", new_recipe_id, "failed once".to_string())
        .await
        .unwrap();
    let retry_wh = serde_json::to_vec(&json!({
        "object": "instagram",
        "entry": [{
            "messaging": [{
                "sender": { "id": "ig_cross_user" },
                "message": {
                    "mid": "m_cross_retry",
                    "text": "https://www.instagram.com/p/BrandNew999/"
                }
            }]
        }]
    }))
    .unwrap();
    let r_wh_retry = app
        .clone()
        .oneshot(
            Request::post("/api/webhook/instagram")
                .header("content-type", "application/json")
                .header(
                    "x-hub-signature-256",
                    sign_body("test-app-secret", &retry_wh),
                )
                .body(Body::from(retry_wh))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_wh_retry.status(), StatusCode::OK);
    assert_eq!(
        read_json(r_wh_retry).await,
        json!({ "status": "accepted", "queued": 1 })
    );

    // DELETE removes active recipe and allows re-ingest of the same URL.
    let del_resp = app
        .clone()
        .oneshot(
            Request::delete(format!("/api/recipes/{r1_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);

    let reingest_resp = app
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "source_url": "https://www.instagram.com/reel/FailedLegacy1/" })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reingest_resp.status(), StatusCode::ACCEPTED);

    // 3. Verify MetaInstagramMessenger::send_duplicate_recipe_reply HTTP payload and auth header.
    let captured_dm: Arc<Mutex<Option<(String, Value)>>> = Arc::new(Mutex::new(None));
    let captured_clone = Arc::clone(&captured_dm);
    let mock_graph = axum::Router::new().route(
        "/me/messages",
        axum::routing::post(
            move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
                let captured = Arc::clone(&captured_clone);
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    *captured.lock().unwrap() = Some((auth, body));
                    (
                        StatusCode::OK,
                        axum::Json(json!({ "message_id": "mid_ok" })),
                    )
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_graph).await;
    });

    let meta_messenger = MetaInstagramMessenger::new(
        reqwest::Client::new(),
        "test-ig-access-token".to_string(),
        format!("http://{addr}"),
    );
    meta_messenger
        .send_duplicate_recipe_reply(
            "ig_rcpt_1",
            "特製カレー",
            "https://app.example/#/recipes/123",
        )
        .await
        .expect("Meta duplicate DM request should succeed");
    server.abort();

    let (auth, body) = captured_dm
        .lock()
        .unwrap()
        .clone()
        .expect("DM request captured");
    assert_eq!(auth, "Bearer test-ig-access-token");
    assert_eq!(body["recipient"]["id"], "ig_rcpt_1");
    let text = body["message"]["text"].as_str().unwrap();
    assert!(text.contains("すでにレシピ登録済み"));
    assert!(text.contains("特製カレー"));
    assert!(text.contains("https://app.example/#/recipes/123"));
}

// ---------------------------------------------------------------------------
// Instagram og:image automatic thumbnail extraction tests
// ---------------------------------------------------------------------------

enum MockOgResult {
    Media(TemporaryMedia),
    Empty,
    Error(String),
}

struct MockOgImageFetcher {
    response: Mutex<MockOgResult>,
    seen_urls: Mutex<Vec<String>>,
}

impl MockOgImageFetcher {
    fn ok(bytes: Vec<u8>, mime_type: &str) -> Self {
        Self {
            response: Mutex::new(MockOgResult::Media(TemporaryMedia {
                bytes,
                mime_type: mime_type.to_string(),
            })),
            seen_urls: Mutex::new(Vec::new()),
        }
    }

    fn none() -> Self {
        Self {
            response: Mutex::new(MockOgResult::Empty),
            seen_urls: Mutex::new(Vec::new()),
        }
    }

    fn err(msg: &str) -> Self {
        Self {
            response: Mutex::new(MockOgResult::Error(msg.to_string())),
            seen_urls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl OgImageFetcher for MockOgImageFetcher {
    async fn fetch_og_image(&self, source_url: &str) -> Result<Option<TemporaryMedia>, AiError> {
        self.seen_urls.lock().unwrap().push(source_url.to_string());
        match &*self.response.lock().unwrap() {
            MockOgResult::Media(media) => Ok(Some(media.clone())),
            MockOgResult::Empty => Ok(None),
            MockOgResult::Error(msg) => Err(AiError::MediaFetch(msg.clone())),
        }
    }
}

#[test]
fn instagram_permalink_and_og_image_url_ssrf_guards() {
    // Allowed HTTPS Instagram permalinks.
    for valid in [
        "https://instagram.com/p/C9AbCdE/",
        "https://www.instagram.com/reel/DM_REEL_123/",
        "https://m.instagram.com/reel/DM_REEL_123/?igsh=abc",
        "https://instagr.am/p/SHORT123/",
        "https://www.instagram.com/chef_user/reel/DM_REEL_456/",
    ] {
        assert!(is_instagram_permalink(valid), "expected permalink: {valid}");
        assert!(
            is_instagram_https_permalink(valid),
            "expected strict HTTPS permalink: {valid}"
        );
    }

    // Disallowed non-HTTPS, credentials, custom port, root/login paths, or spoofed hosts.
    for blocked in [
        "http://www.instagram.com/reel/DM_REEL_123/",
        "https://user:pass@www.instagram.com/reel/DM_REEL_123/",
        "https://www.instagram.com:8443/reel/DM_REEL_123/",
        "https://www.instagram.com/",
        "https://www.instagram.com",
        "https://www.instagram.com/accounts/login/?next=%2Freel%2Fabc%2F",
        "https://evil-instagram.com/reel/DM_REEL_123/",
        "https://www.instagram.com.evil.example/reel/DM_REEL_123/",
        "https://127.0.0.1/reel/DM_REEL_123/",
        "https://localhost/reel/DM_REEL_123/",
        "not-a-url",
    ] {
        assert!(
            !is_instagram_https_permalink(blocked),
            "expected rejection for: {blocked}"
        );
    }

    // Domain boundary enforcement for Meta CDN hosts.
    assert!(is_direct_media_url(
        "https://scontent-nrt1-1.cdninstagram.com/v/t51.2885-15/12345_n"
    ));
    assert!(is_direct_media_url("https://scontent.xx.fbcdn.net/v/cover"));
    assert!(!is_direct_media_url(
        "https://evilcdninstagram.com/v/not-meta"
    ));
    assert!(!is_direct_media_url("https://evilfbcdn.net/v/not-meta"));

    // Allowed og:image URLs.
    for valid_img in [
        "https://scontent-nrt1-1.cdninstagram.com/v/t51.2885-15/cover_n.jpg?stp=dst-jpg&_nc_cat=101&oh=abc&oe=def",
        "https://scontent.cdninstagram.com/v/t51.2885-15/cover_without_ext?oh=123",
        "https://scontent.xx.fbcdn.net/v/t51.2885-15/cover.webp",
        "https://images.example.com/photos/dish.jpg",
        "https://images.example.com/photos/dish.png?w=720",
    ] {
        assert!(
            is_allowed_og_image_url(valid_img),
            "expected allowed og:image URL: {valid_img}"
        );
    }

    // Blocked og:image URLs (HTTP, local/private IPs, credentials, non-image, spoofed CDN).
    for blocked_img in [
        "http://scontent.cdninstagram.com/v/cover.jpg",
        "https://user:pass@scontent.cdninstagram.com/v/cover.jpg",
        "https://127.0.0.1/cover.jpg",
        "https://169.254.169.254/latest/meta-data/cover.jpg",
        "https://[::1]/cover.jpg",
        "https://localhost/cover.jpg",
        "https://metadata.google.internal/cover.jpg",
        "https://example.com/not-an-image",
        "https://example.com/reel.mp4",
        "https://evilcdninstagram.com/not-an-image",
        "javascript:alert(1)",
        "data:image/jpeg;base64,/9j/4AAQ",
    ] {
        assert!(
            !is_allowed_og_image_url(blocked_img),
            "expected blocked og:image URL: {blocked_img}"
        );
    }
}

#[test]
fn og_image_html_parser_and_entity_decoder() {
    // Entity decoding is single-pass and handles named, decimal, and hex entities.
    assert_eq!(
        decode_html_entities("a&amp;b&#x26;c&#X26;d&#38;e&quot;f&apos;g&lt;h&gt;"),
        "a&b&c&d&e\"f'g<h>"
    );
    assert_eq!(
        decode_html_entities("https://scontent.cdninstagram.com/v/a.jpg?x=1&amp;amp;y=2"),
        "https://scontent.cdninstagram.com/v/a.jpg?x=1&amp;y=2"
    );

    // Standard property="og:image" content="..." with Instagram signed query params.
    let standard = r#"<!DOCTYPE html><html><head>
        <title>極上鶏チャーシュー | Instagram</title>
        <meta property="og:image" content="https://scontent-nrt1-1.cdninstagram.com/v/t51.2885-15/12345_n.jpg?stp=dst-jpg&amp;_nc_cat=101&amp;oh=AbC_123&amp;oe=67890" />
    </head></html>"#;
    assert_eq!(
        extract_og_image_url(standard).as_deref(),
        Some("https://scontent-nrt1-1.cdninstagram.com/v/t51.2885-15/12345_n.jpg?stp=dst-jpg&_nc_cat=101&oh=AbC_123&oe=67890")
    );

    // Reversed attribute order + numeric hex entity + single quotes + multiline.
    let reversed = r#"<html><head>
        <META
            content='https://scontent.cdninstagram.com/v/rev.jpg?a=1&#x26;b=2'
            property='og:image'
        >
    </head></html>"#;
    assert_eq!(
        extract_og_image_url(reversed).as_deref(),
        Some("https://scontent.cdninstagram.com/v/rev.jpg?a=1&b=2")
    );

    // name="og:image" and unquoted attributes with decimal entity.
    let name_og = r#"<meta name=og:image content=https://scontent.cdninstagram.com/v/unquoted.jpg?a=1&#38;b=2/>"#;
    assert_eq!(
        extract_og_image_url(name_og).as_deref(),
        Some("https://scontent.cdninstagram.com/v/unquoted.jpg?a=1&b=2")
    );

    // Fallback to twitter:image when og:image is absent.
    let twitter_only = r#"<meta name="twitter:image" content="https://scontent.xx.fbcdn.net/v/tw_cover.jpg?k=1&amp;v=2">"#;
    assert_eq!(
        extract_og_image_url(twitter_only).as_deref(),
        Some("https://scontent.xx.fbcdn.net/v/tw_cover.jpg?k=1&v=2")
    );

    // og:image takes precedence over an earlier twitter:image.
    let both = r#"<head>
        <meta name="twitter:image" content="https://scontent.xx.fbcdn.net/v/tw_cover.jpg">
        <meta property="og:image" content="https://scontent.cdninstagram.com/v/og_cover.jpg">
    </head>"#;
    assert_eq!(
        extract_og_image_url(both).as_deref(),
        Some("https://scontent.cdninstagram.com/v/og_cover.jpg")
    );

    // Ignores HTML comments, <script>, <style>, handles '>' inside quotes, and skips unsafe http://.
    let tricky = r#"<html><head>
        <!-- <meta property="og:image" content="https://scontent.cdninstagram.com/v/commented.jpg"> -->
        <script>const html = '<meta property="og:image" content="https://scontent.cdninstagram.com/v/script.jpg">';</script>
        <style>/* <meta property="og:image" content="https://scontent.cdninstagram.com/v/style.jpg"> */</style>
        <meta name="description" content="簡単 > 時短レシピ">
        <meta property="og:image" content="http://scontent.cdninstagram.com/v/insecure.jpg">
        <meta property="og:image:secure_url" content="https://scontent.cdninstagram.com/v/secure.jpg?ok=1">
    </head></html>"#;
    assert_eq!(
        extract_og_image_url(tricky).as_deref(),
        Some("https://scontent.cdninstagram.com/v/secure.jpg?ok=1")
    );

    // Unsafe og:image values return None.
    let unsafe_only = r#"<meta property="og:image" content="https://127.0.0.1/secret.jpg">"#;
    assert_eq!(extract_og_image_url(unsafe_only), None);
}

#[test]
fn raw_og_image_fallback_encoding_validates_magic_and_size() {
    let jpeg = b"\xff\xd8\xff\xe0small-jpeg-bytes";
    let encoded_jpeg = encode_safe_image_data_url(jpeg).expect("valid JPEG should encode");
    assert!(encoded_jpeg.starts_with("data:image/jpeg;base64,"));
    assert!(validate_cover_image(&encoded_jpeg).is_ok());

    let png = b"\x89PNG\r\n\x1a\nsmall-png-bytes";
    let encoded_png = encode_safe_image_data_url(png).expect("valid PNG should encode");
    assert!(encoded_png.starts_with("data:image/png;base64,"));
    assert!(validate_cover_image(&encoded_png).is_ok());

    let webp = b"RIFF\x10\x00\x00\x00WEBPsmall-webp";
    let encoded_webp = encode_safe_image_data_url(webp).expect("valid WebP should encode");
    assert!(encoded_webp.starts_with("data:image/webp;base64,"));
    assert!(validate_cover_image(&encoded_webp).is_ok());

    // Rejects non-image payloads (HTML, SVG, empty).
    assert_eq!(encode_safe_image_data_url(b""), None);
    assert_eq!(encode_safe_image_data_url(b"<svg onload=alert(1)>"), None);
    assert_eq!(encode_safe_image_data_url(b"<html>login</html>"), None);

    // Rejects oversized JPEG exceeding MAX_COVER_IMAGE_LEN after base64 encoding.
    let mut oversized = vec![0xFF, 0xD8, 0xFF, 0xE0];
    oversized.resize(MAX_COVER_IMAGE_LEN, 0xAA);
    assert_eq!(encode_safe_image_data_url(&oversized), None);
}

#[tokio::test]
async fn http_og_image_fetcher_skips_disallowed_urls_without_network() {
    let fetcher = HttpOgImageFetcher::new(14 * 1024 * 1024);
    for disallowed in [
        "http://www.instagram.com/reel/HTTP_ONLY/",
        "https://example.com/recipe/123",
        "https://127.0.0.1/reel/LOOPBACK/",
        "https://www.instagram.com/",
        "https://www.instagram.com/accounts/login/",
    ] {
        let res = fetcher
            .fetch_og_image(disallowed)
            .await
            .expect("disallowed source URL should cleanly return Ok(None)");
        assert!(res.is_none(), "expected None for {disallowed}");
    }
}

#[tokio::test]
async fn pipeline_instagram_og_image_stage1_stage2_fallback_preserve_and_best_effort() {
    let raw_og_jpeg = b"\xff\xd8\xff\xe0instagram-og-cover-raw".to_vec();
    let normalized_og_jpeg = format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0ffmpeg-normalized-og-cover")
    );
    let expected_raw_fallback = encode_safe_image_data_url(&raw_og_jpeg).unwrap();
    let user_jpeg = format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0user-manual-cover")
    );

    // 1. Stage 1 only (Instagram Reel DM without media_url) -> fetches og:image, normalizes via ThumbnailExtractor, persists cover_image.
    let repo = Arc::new(InMemoryRecipeRepository::new());
    let og_fetcher = Arc::new(MockOgImageFetcher::ok(raw_og_jpeg.clone(), "image/jpeg"));
    let extractor = Arc::new(MockThumbnailExtractor::returning(Some(
        normalized_og_jpeg.clone(),
    )));
    let messenger = Arc::new(RecordingMessenger::default());
    let pipeline = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("リール照り焼きチキン", false))),
            None,
        )),
        Arc::new(MockMediaFetcher::err("unused")),
        extractor.clone(),
        messenger.clone(),
        "https://magician.example.com".to_string(),
    )
    .with_og_image_fetcher(og_fetcher.clone());

    let rec1 = repo
        .create(Recipe::new_processing(
            "default",
            "解析中",
            Some("https://www.instagram.com/reel/REEL_OG_1/".to_string()),
            None,
        ))
        .await
        .unwrap();
    pipeline
        .execute(PipelineJob {
            recipe_id: rec1.id,
            owner_id: "default".to_string(),
            caption: Some("絶品照り焼き".to_string()),
            source_url: Some("https://www.instagram.com/reel/REEL_OG_1/".to_string()),
            source_author: Some("@chef".to_string()),
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: Some("ig-user-1".to_string()),
        })
        .await;

    let saved1 = repo.get("default", rec1.id).await.unwrap().unwrap();
    assert_eq!(saved1.status, RecipeStatus::Ready);
    assert_eq!(saved1.title, "リール照り焼きチキン");
    assert_eq!(
        saved1.cover_image.as_deref(),
        Some(normalized_og_jpeg.as_str())
    );
    assert_eq!(
        *og_fetcher.seen_urls.lock().unwrap(),
        vec!["https://www.instagram.com/reel/REEL_OG_1/".to_string()]
    );
    assert_eq!(*extractor.seen_hints.lock().unwrap(), vec![None]);
    assert_eq!(
        *extractor.seen_mimes.lock().unwrap(),
        vec!["image/jpeg".to_string()]
    );
    assert_eq!(messenger.replies.lock().unwrap().len(), 1);

    // 2. Stage 1 only when ThumbnailExtractor returns None -> falls back to validated raw JPEG data URL.
    let rec2 = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    let pipeline_raw_fallback = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("フォールバック保存", false))),
            None,
        )),
        Arc::new(MockMediaFetcher::err("unused")),
        Arc::new(MockThumbnailExtractor::returning(None)),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_og_image_fetcher(Arc::new(MockOgImageFetcher::ok(
        raw_og_jpeg.clone(),
        "image/jpeg",
    )));
    pipeline_raw_fallback
        .execute(PipelineJob {
            recipe_id: rec2.id,
            owner_id: "default".to_string(),
            caption: Some("キャプション".to_string()),
            source_url: Some("https://www.instagram.com/reel/REEL_OG_RAW/".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;

    let saved2 = repo.get("default", rec2.id).await.unwrap().unwrap();
    assert_eq!(saved2.status, RecipeStatus::Ready);
    assert_eq!(
        saved2.cover_image.as_deref(),
        Some(expected_raw_fallback.as_str())
    );

    // 3. Stage 2 thumbnail extraction returns None -> falls back to og:image.
    let rec3 = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    let og_fetcher_s2 = Arc::new(MockOgImageFetcher::ok(raw_og_jpeg.clone(), "image/jpeg"));
    let pipeline_s2_miss = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("下書き", false))),
            Some(Ok(sample_extracted("Stage2サムネ失敗時OG補完", false))),
        )),
        Arc::new(MockMediaFetcher::ok(vec![0, 0, 0, 24], "video/mp4")),
        Arc::new(MockThumbnailExtractor::returning(None)),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_og_image_fetcher(og_fetcher_s2.clone());
    pipeline_s2_miss
        .execute(PipelineJob {
            recipe_id: rec3.id,
            owner_id: "default".to_string(),
            caption: Some("動画付き投稿".to_string()),
            source_url: Some("https://www.instagram.com/reel/REEL_STAGE2_MISS/".to_string()),
            source_author: None,
            media_url: Some("https://scontent.cdninstagram.com/v/reel.mp4".to_string()),
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;

    let saved3 = repo.get("default", rec3.id).await.unwrap().unwrap();
    assert_eq!(saved3.status, RecipeStatus::Ready);
    assert_eq!(saved3.title, "Stage2サムネ失敗時OG補完");
    assert_eq!(
        saved3.cover_image.as_deref(),
        Some(expected_raw_fallback.as_str())
    );
    assert_eq!(
        *og_fetcher_s2.seen_urls.lock().unwrap(),
        vec!["https://www.instagram.com/reel/REEL_STAGE2_MISS/".to_string()]
    );

    // 4. Existing user-specified cover_image must NEVER be overwritten by og:image.
    let rec4 = repo
        .create(
            Recipe::new_processing("default", "手動写真あり", None, None)
                .with_cover_image(Some(user_jpeg.clone())),
        )
        .await
        .unwrap();
    let pipeline_preserve = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("手動写真維持", false))),
            None,
        )),
        Arc::new(MockMediaFetcher::err("unused")),
        Arc::new(MockThumbnailExtractor::returning(Some(
            normalized_og_jpeg.clone(),
        ))),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_og_image_fetcher(Arc::new(MockOgImageFetcher::ok(
        raw_og_jpeg.clone(),
        "image/jpeg",
    )));
    pipeline_preserve
        .execute(PipelineJob {
            recipe_id: rec4.id,
            owner_id: "default".to_string(),
            caption: Some("手動写真あり".to_string()),
            source_url: Some("https://www.instagram.com/reel/REEL_PRESERVE/".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;

    let saved4 = repo.get("default", rec4.id).await.unwrap().unwrap();
    assert_eq!(saved4.status, RecipeStatus::Ready);
    assert_eq!(saved4.cover_image.as_deref(), Some(user_jpeg.as_str()));

    // 5. Non-Instagram source_url does NOT trigger og:image fetcher.
    let rec5 = repo
        .create(Recipe::new_processing("default", "外部サイト", None, None))
        .await
        .unwrap();
    let og_fetcher_unused = Arc::new(MockOgImageFetcher::ok(raw_og_jpeg.clone(), "image/jpeg"));
    let pipeline_non_ig = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("外部ブログのレシピ", false))),
            None,
        )),
        Arc::new(MockMediaFetcher::err("unused")),
        Arc::new(MockThumbnailExtractor::returning(Some(
            normalized_og_jpeg.clone(),
        ))),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_og_image_fetcher(og_fetcher_unused.clone());
    pipeline_non_ig
        .execute(PipelineJob {
            recipe_id: rec5.id,
            owner_id: "default".to_string(),
            caption: Some("外部ブログ".to_string()),
            source_url: Some("https://example.com/recipes/curry".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;

    let saved5 = repo.get("default", rec5.id).await.unwrap().unwrap();
    assert_eq!(saved5.status, RecipeStatus::Ready);
    assert_eq!(saved5.cover_image, None);
    assert!(og_fetcher_unused.seen_urls.lock().unwrap().is_empty());

    // 6. AUTO_COVER_THUMBNAIL=false (NoopThumbnailExtractor + NoopOgImageFetcher) leaves cover_image None.
    let rec6 = repo
        .create(Recipe::new_processing(
            "default",
            "自動サムネ無効",
            None,
            None,
        ))
        .await
        .unwrap();
    let pipeline_disabled = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("自動サムネ無効", false))),
            None,
        )),
        Arc::new(MockMediaFetcher::err("unused")),
        Arc::new(NoopThumbnailExtractor),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_og_image_fetcher(Arc::new(NoopOgImageFetcher));
    pipeline_disabled
        .execute(PipelineJob {
            recipe_id: rec6.id,
            owner_id: "default".to_string(),
            caption: Some("リール".to_string()),
            source_url: Some("https://www.instagram.com/reel/REEL_DISABLED/".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
    let saved6 = repo.get("default", rec6.id).await.unwrap().unwrap();
    assert_eq!(saved6.status, RecipeStatus::Ready);
    assert_eq!(saved6.cover_image, None);

    // 7. Complete best-effort: og:image fetch errors, empty result, or non-image payload NEVER fail Ready transition.
    for failing_fetcher in [
        Arc::new(MockOgImageFetcher::err("404 Not Found")) as Arc<dyn OgImageFetcher>,
        Arc::new(MockOgImageFetcher::none()) as Arc<dyn OgImageFetcher>,
        Arc::new(MockOgImageFetcher::ok(
            b"<html>login</html>".to_vec(),
            "text/html",
        )) as Arc<dyn OgImageFetcher>,
    ] {
        let rec = repo
            .create(Recipe::new_processing("default", "エラー許容", None, None))
            .await
            .unwrap();
        let p = RecipePipeline::new(
            repo.clone(),
            Arc::new(MockAiClient::new(
                Some(Ok(sample_extracted("OG失敗でもReady", false))),
                None,
            )),
            Arc::new(MockMediaFetcher::err("unused")),
            Arc::new(MockThumbnailExtractor::returning(None)),
            Arc::new(RecordingMessenger::default()),
            "https://magician.example.com".to_string(),
        )
        .with_og_image_fetcher(failing_fetcher);
        p.execute(PipelineJob {
            recipe_id: rec.id,
            owner_id: "default".to_string(),
            caption: Some("非公開リール".to_string()),
            source_url: Some("https://www.instagram.com/reel/REEL_PRIVATE/".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;

        let saved = repo.get("default", rec.id).await.unwrap().unwrap();
        assert_eq!(saved.status, RecipeStatus::Ready);
        assert_eq!(saved.title, "OG失敗でもReady");
        assert_eq!(saved.cover_image, None);
    }
}

#[tokio::test]
async fn instagram_dm_reel_permalink_only_webhook_populates_og_image_cover() {
    let repo = Arc::new(InMemoryRecipeRepository::new());
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let secret = "ig-og-webhook-secret";
    let cfg = AppConfig {
        instagram_app_secret: Some(secret.to_string()),
        ..Default::default()
    };
    let app = build_router(AppState {
        repo: repo.clone(),
        dispatcher: dispatcher.clone(),
        messenger: Arc::new(magician_backend::instagram::NoopInstagramMessenger),
        config: Arc::new(cfg),
    });

    // Real production DM reel share shape: payload.url is the Instagram permalink (media_url = None).
    let webhook_body = serde_json::to_vec(&json!({
        "object": "instagram",
        "entry": [{
            "id": "ig-page-1",
            "messaging": [{
                "sender": { "id": "user-og-1" },
                "message": {
                    "mid": "mid-reel-permalink-only",
                    "attachments": [{
                        "type": "ig_reel",
                        "payload": {
                            "url": "https://www.instagram.com/reel/REAL_DM_PERMALINK/",
                            "title": "10分で完成！濃厚明太クリームうどん"
                        }
                    }]
                }
            }]
        }]
    }))
    .unwrap();
    let sig = sign_body(secret, &webhook_body);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/webhook/instagram")
                .header("content-type", "application/json")
                .header("x-hub-signature-256", sig)
                .body(Body::from(webhook_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let job = dispatcher.jobs.lock().unwrap().pop().unwrap();
    assert_eq!(
        job.source_url.as_deref(),
        Some("https://www.instagram.com/reel/REAL_DM_PERMALINK/")
    );
    assert_eq!(job.media_url, None);

    let expected_cover = format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0mentai-udon-og-cover")
    );
    let pipeline = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("濃厚明太クリームうどん", false))),
            None,
        )),
        Arc::new(MockMediaFetcher::err(
            "Stage 2 must not run without media_url",
        )),
        Arc::new(MockThumbnailExtractor::returning(Some(
            expected_cover.clone(),
        ))),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_og_image_fetcher(Arc::new(MockOgImageFetcher::ok(
        b"\xff\xd8\xff\xe0raw-mentai-cover".to_vec(),
        "image/jpeg",
    )));
    pipeline.execute(job).await;

    let list = repo
        .list("default", &RecipeFilter::default())
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].status, RecipeStatus::Ready);
    assert_eq!(list[0].title, "濃厚明太クリームうどん");
    assert_eq!(
        list[0].cover_image.as_deref(),
        Some(expected_cover.as_str())
    );
}

#[tokio::test]
async fn og_image_review_regressions_utf8_port443_stage2_priority_and_fallbacks() {
    // 1. UTF-8 multibyte character straddling byte index 16 after '&' must NEVER panic.
    let multibyte = "&name=おいしい料理のレシピ";
    assert_eq!(decode_html_entities(multibyte), multibyte);
    let multibyte_html = r#"<meta property="og:image" content="https://scontent.cdninstagram.com/v/img.jpg?tag=1&name=おいしい料理&amp;ok=1">"#;
    let extracted_mb = extract_og_image_url(multibyte_html).expect("must extract without panic");
    assert!(extracted_mb.contains("&ok=1"));

    // 2. Non-443 HTTPS port on og:image URL must be rejected.
    assert!(!is_allowed_og_image_url(
        "https://scontent.cdninstagram.com:8443/v/cover.jpg"
    ));
    assert!(!is_allowed_og_image_url(
        "https://images.example.com:8443/photo.jpg"
    ));

    let raw_og_jpeg = b"\xff\xd8\xff\xe0og-fallback-jpeg".to_vec();
    let expected_raw_og = encode_safe_image_data_url(&raw_og_jpeg).unwrap();
    let stage2_jpeg = format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0stage2-video-frame")
    );
    let user_jpeg = format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0user-manual-photo")
    );

    let repo = Arc::new(InMemoryRecipeRepository::new());

    // 3. Stage 2 succeeds with valid thumbnail -> OgImageFetcher must NOT be called.
    let og_unused = Arc::new(MockOgImageFetcher::ok(raw_og_jpeg.clone(), "image/jpeg"));
    let p_s2_ok = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("下書き", false))),
            Some(Ok(sample_extracted("Stage2サムネ成功", false))),
        )),
        Arc::new(MockMediaFetcher::ok(vec![0, 0, 0, 24], "video/mp4")),
        Arc::new(MockThumbnailExtractor::returning(Some(stage2_jpeg.clone()))),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_og_image_fetcher(og_unused.clone());
    let r_s2_ok = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    p_s2_ok
        .execute(PipelineJob {
            recipe_id: r_s2_ok.id,
            owner_id: "default".to_string(),
            caption: Some("動画付き".to_string()),
            source_url: Some("https://www.instagram.com/reel/STAGE2_OK/".to_string()),
            source_author: None,
            media_url: Some("https://scontent.cdninstagram.com/v/reel.mp4".to_string()),
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
    let saved_s2_ok = repo.get("default", r_s2_ok.id).await.unwrap().unwrap();
    assert_eq!(saved_s2_ok.status, RecipeStatus::Ready);
    assert_eq!(
        saved_s2_ok.cover_image.as_deref(),
        Some(stage2_jpeg.as_str())
    );
    assert!(og_unused.seen_urls.lock().unwrap().is_empty());

    // 4. Stage 2 fails (e.g. expired media_url) -> preserves Stage 1 draft AND resolves og:image cover.
    let og_s2_err = Arc::new(MockOgImageFetcher::ok(raw_og_jpeg.clone(), "image/jpeg"));
    let p_s2_err = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("Stage1下書き維持", false))),
            Some(Err("upstream failed".to_string())),
        )),
        Arc::new(MockMediaFetcher::err("403 expired URL")),
        Arc::new(MockThumbnailExtractor::returning(None)),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_og_image_fetcher(og_s2_err.clone());
    let r_s2_err = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    p_s2_err
        .execute(PipelineJob {
            recipe_id: r_s2_err.id,
            owner_id: "default".to_string(),
            caption: Some("期限切れ動画URL".to_string()),
            source_url: Some("https://www.instagram.com/reel/STAGE2_ERR/".to_string()),
            source_author: None,
            media_url: Some("https://scontent.cdninstagram.com/v/expired.mp4".to_string()),
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
    let saved_s2_err = repo.get("default", r_s2_err.id).await.unwrap().unwrap();
    assert_eq!(saved_s2_err.status, RecipeStatus::Ready);
    assert_eq!(saved_s2_err.title, "Stage1下書き維持");
    assert_eq!(
        saved_s2_err.cover_image.as_deref(),
        Some(expected_raw_og.as_str())
    );
    assert_eq!(
        *og_s2_err.seen_urls.lock().unwrap(),
        vec!["https://www.instagram.com/reel/STAGE2_ERR/".to_string()]
    );

    // 5. Stage 2 failure fallback still preserves an existing user-specified cover_image.
    let r_s2_err_user = repo
        .create(
            Recipe::new_processing("default", "手動写真あり", None, None)
                .with_cover_image(Some(user_jpeg.clone())),
        )
        .await
        .unwrap();
    p_s2_err
        .execute(PipelineJob {
            recipe_id: r_s2_err_user.id,
            owner_id: "default".to_string(),
            caption: Some("期限切れ動画URL".to_string()),
            source_url: Some("https://www.instagram.com/reel/STAGE2_ERR_USER/".to_string()),
            source_author: None,
            media_url: Some("https://scontent.cdninstagram.com/v/expired.mp4".to_string()),
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
    let saved_s2_err_user = repo
        .get("default", r_s2_err_user.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved_s2_err_user.status, RecipeStatus::Ready);
    assert_eq!(
        saved_s2_err_user.cover_image.as_deref(),
        Some(user_jpeg.as_str())
    );

    // 6. Invalid ThumbnailExtractor output in Stage 2 AND in og:image normalization cleanly falls back to safe raw JPEG.
    let p_invalid_ext = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("下書き", false))),
            Some(Ok(sample_extracted("不正抽出出力フォールバック", false))),
        )),
        Arc::new(MockMediaFetcher::ok(vec![0, 0, 0, 24], "video/mp4")),
        Arc::new(MockThumbnailExtractor::returning(Some(
            "javascript:alert(1)".to_string(),
        ))),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_og_image_fetcher(Arc::new(MockOgImageFetcher::ok(raw_og_jpeg, "image/jpeg")));
    let r_invalid_ext = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    p_invalid_ext
        .execute(PipelineJob {
            recipe_id: r_invalid_ext.id,
            owner_id: "default".to_string(),
            caption: Some("動画付き".to_string()),
            source_url: Some("https://www.instagram.com/reel/INVALID_EXT/".to_string()),
            source_author: None,
            media_url: Some("https://scontent.cdninstagram.com/v/reel.mp4".to_string()),
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
    let saved_invalid_ext = repo
        .get("default", r_invalid_ext.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved_invalid_ext.status, RecipeStatus::Ready);
    assert_eq!(
        saved_invalid_ext.cover_image.as_deref(),
        Some(expected_raw_og.as_str())
    );
}

// ---------------------------------------------------------------------------
// 9. Instagram embed MP4 video resolution & Stage 2 pipeline integration tests
// ---------------------------------------------------------------------------

struct MockEmbedVideoResolver {
    result: Mutex<Result<Option<String>, String>>,
    seen_urls: Mutex<Vec<String>>,
}

impl MockEmbedVideoResolver {
    fn ok(url: &str) -> Self {
        Self {
            result: Mutex::new(Ok(Some(url.to_string()))),
            seen_urls: Mutex::new(Vec::new()),
        }
    }

    fn none() -> Self {
        Self {
            result: Mutex::new(Ok(None)),
            seen_urls: Mutex::new(Vec::new()),
        }
    }

    fn err(msg: &str) -> Self {
        Self {
            result: Mutex::new(Err(msg.to_string())),
            seen_urls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl EmbedVideoResolver for MockEmbedVideoResolver {
    async fn resolve_video_url(&self, source_url: &str) -> Result<Option<String>, AiError> {
        self.seen_urls.lock().unwrap().push(source_url.to_string());
        match self.result.lock().unwrap().clone() {
            Ok(url) => Ok(url),
            Err(msg) => Err(AiError::MediaFetch(msg)),
        }
    }
}

#[test]
fn build_instagram_embed_url_normalization_and_rejection() {
    // Valid permalinks across /reel/, /reels/, /p/, /tv/ with query/fragment and host variants.
    assert_eq!(
        build_instagram_embed_url("https://www.instagram.com/reel/AbC_123-xyz/").as_deref(),
        Some("https://www.instagram.com/reel/AbC_123-xyz/embed/captioned/")
    );
    assert_eq!(
        build_instagram_embed_url("https://instagram.com/reels/REEL99?igsh=foo&utm_source=ig_web")
            .as_deref(),
        Some("https://www.instagram.com/reel/REEL99/embed/captioned/")
    );
    assert_eq!(
        build_instagram_embed_url("https://m.instagram.com/p/POST_42/?img_index=1#top").as_deref(),
        Some("https://www.instagram.com/p/POST_42/embed/captioned/")
    );
    assert_eq!(
        build_instagram_embed_url("https://instagr.am/tv/TV_88-aa").as_deref(),
        Some("https://www.instagram.com/tv/TV_88-aa/embed/captioned/")
    );
    assert_eq!(
        build_instagram_embed_url("HTTPS://WWW.INSTAGRAM.COM/REEL/UpperCase_1/").as_deref(),
        Some("https://www.instagram.com/reel/UpperCase_1/embed/captioned/")
    );

    // Rejected: non-Instagram host, HTTP, login, extra path segments, traversal, bad shortcode, creds, non-443 port.
    for rejected in [
        "http://www.instagram.com/reel/ABC123/",
        "https://example.com/reel/ABC123/",
        "https://www.instagram.com.evil.com/reel/ABC123/",
        "https://www.instagram.com/accounts/login/",
        "https://www.instagram.com/",
        "https://www.instagram.com/reel/",
        "https://www.instagram.com/reel/ABC123/extra/",
        "https://www.instagram.com/reel/ABC123//",
        "https://www.instagram.com/stories/user/12345/",
        "https://www.instagram.com/reel/../accounts/login/",
        "https://www.instagram.com/accounts/../reel/ABC123/",
        "https://www.instagram.com/reel/%2e%2e/ABC123/",
        "https://www.instagram.com/reel/ABC%2fDEF/",
        "https://www.instagram.com/reel/bad.code/",
        "https://www.instagram.com/reel/bad$code/",
        "https://user:pass@www.instagram.com/reel/ABC123/",
        "https://www.instagram.com:8443/reel/ABC123/",
        "https://www.instagram.com/reel/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/",
    ] {
        assert_eq!(
            build_instagram_embed_url(rejected),
            None,
            "expected None for {rejected}"
        );
    }
}

#[test]
fn extract_embed_video_url_escaped_standard_validation_and_utf8_safety() {
    // 1. Real Instagram embed JS-escaped JSON (\"video_url\":\"https:\\\/\\\/...\\u0026...\").
    let escaped_real = r#"<script>s.handle("{\"gql_data\":{\"shortcode_media\":{\"video_url\":\"https:\\\/\\\/instagram.fnrt1-1.fna.fbcdn.net\\\/v\\\/t50.2886-16\\\/12345_n.mp4?efg=abc\\u0026_nc_ht=instagram.fnrt1-1.fna.fbcdn.net\\u0026oh=xyz\\u003d1\"}}}");</script>"#;
    assert_eq!(
        extract_embed_video_url(escaped_real).as_deref(),
        Some("https://instagram.fnrt1-1.fna.fbcdn.net/v/t50.2886-16/12345_n.mp4?efg=abc&_nc_ht=instagram.fnrt1-1.fna.fbcdn.net&oh=xyz=1")
    );

    // 2. JS-escaped JSON with double backslash + slash (\\/).
    let escaped_double_slash = r#"{\"video_url\":\"https:\\/\\/scontent-nrt1-1.cdninstagram.com\\/v\\/reel.mp4?a=1\\u0026b=2\"}"#;
    assert_eq!(
        extract_embed_video_url(escaped_double_slash).as_deref(),
        Some("https://scontent-nrt1-1.cdninstagram.com/v/reel.mp4?a=1&b=2")
    );

    // 3. Standard JSON with single-level escapes and whitespace around colon.
    let standard_json = r#"{"shortcode_media": {"video_url" : "https:\/\/video.cdninstagram.com\/v\/clip.mp4?oh=Ab1\u0026oe=6789\u003d"}}"#;
    assert_eq!(
        extract_embed_video_url(standard_json).as_deref(),
        Some("https://video.cdninstagram.com/v/clip.mp4?oh=Ab1&oe=6789=")
    );

    // 4. Skips null / empty / disallowed first video_url and picks a later valid Meta CDN URL.
    let multiple = r#"{"items":[{"video_url":null},{"video_url":""},{"video_url":"https://evil.example.com/fake.mp4"},{"video_url":"https://lookaside.fbsbx.com/ig_messaging_cdn/reel.mp4?k=1"}]}"#;
    assert_eq!(
        extract_embed_video_url(multiple).as_deref(),
        Some("https://lookaside.fbsbx.com/ig_messaging_cdn/reel.mp4?k=1")
    );

    // 5. Non-video post (image-only / video_url: null) returns None.
    assert_eq!(
        extract_embed_video_url(r#"{"shortcode_media":{"is_video":false,"video_url":null}}"#),
        None
    );
    assert_eq!(
        extract_embed_video_url(r#"<html><body>No video here</body></html>"#),
        None
    );

    // 6. Rejects non-Meta CDN hosts, HTTP, non-443 ports, credentials, and IP literals.
    for disallowed_url in [
        "https://evil.example.com/video.mp4",
        "https://fbcdn.net.evil.com/video.mp4",
        "https://notcdninstagram.com/video.mp4",
        "http://scontent.cdninstagram.com/v/insecure.mp4",
        "https://scontent.cdninstagram.com:8443/v/port.mp4",
        "https://user:pass@scontent.cdninstagram.com/v/cred.mp4",
        "https://127.0.0.1/v/local.mp4",
        "https://93.184.216.34/v/ip.mp4",
        "https://localhost/v/local.mp4",
    ] {
        assert!(
            !is_allowed_embed_video_url(disallowed_url),
            "expected disallowed for {disallowed_url}"
        );
        let html = format!(r#"{{"video_url":"{disallowed_url}"}}"#);
        assert_eq!(
            extract_embed_video_url(&html),
            None,
            "expected None for embedded {disallowed_url}"
        );
    }

    // 7. UTF-8 multibyte boundaries and adversarial backslash before multibyte chars never panic.
    let utf8_tricky = "料理レシピ日本語テスト{\"video_url\":\"https://evil.example.com/\\あ\"}さらに日本語\\\"video_url\\\":\\\"https:\\\\\\/\\\\\\/scontent.cdninstagram.com\\\\\\/v\\\\\\/ok.mp4?tag=1\\\\u0026x=2\\\"";
    assert_eq!(
        extract_embed_video_url(utf8_tricky).as_deref(),
        Some("https://scontent.cdninstagram.com/v/ok.mp4?tag=1&x=2")
    );
    let unterminated_utf8 = "{\"video_url\":\"日本語テスト\\あ";
    assert_eq!(extract_embed_video_url(unterminated_utf8), None);
}

#[tokio::test]
async fn http_embed_video_resolver_skips_disallowed_urls_without_network() {
    let resolver = HttpEmbedVideoResolver::new();
    for disallowed in [
        "http://www.instagram.com/reel/HTTP_ONLY/",
        "https://example.com/reel/EXTERNAL/",
        "https://127.0.0.1/reel/LOOPBACK/",
        "https://www.instagram.com/",
        "https://www.instagram.com/accounts/login/",
        "https://www.instagram.com/reel/bad..code/",
    ] {
        let res = resolver
            .resolve_video_url(disallowed)
            .await
            .expect("disallowed URL should cleanly return Ok(None)");
        assert!(res.is_none(), "expected None for {disallowed}");
    }

    assert!(!NoopEmbedVideoResolver.is_enabled());
    assert_eq!(
        NoopEmbedVideoResolver
            .resolve_video_url("https://www.instagram.com/reel/ABC/")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn pipeline_embed_video_resolution_stage2_and_og_image_fallback() {
    let stage2_cover = format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0best-frame-cut-from-mp4")
    );
    let raw_og_jpeg = b"\xff\xd8\xff\xe0fallback-og-cover".to_vec();
    let expected_og_cover = encode_safe_image_data_url(&raw_og_jpeg).unwrap();
    let user_cover = format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0manual-user-cover")
    );
    let resolved_mp4_url =
        "https://instagram.fnrt1-1.fna.fbcdn.net/v/t50.2886-16/reel_demo.mp4?oh=abc&oe=123";

    // 1. media_url=None + Instagram permalink + EmbedVideoResolver succeeds ->
    //    Stage 1 persists Enriching, Stage 2 enriches from MP4 + extracts best-frame thumbnail,
    //    OgImageFetcher is NOT called, final status is Ready.
    let mem_repo = Arc::new(InMemoryRecipeRepository::new());
    let repo = Arc::new(StatusTrackingRepo::new(mem_repo));
    let mut stage2_extracted = sample_extracted("動画解析済み・極上親子丼", false);
    stage2_extracted.cover_timestamp_seconds = Some(18.5);
    let ai = Arc::new(MockAiClient::new(
        Some(Ok(sample_extracted("仮下書き・親子丼", false))),
        Some(Ok(stage2_extracted)),
    ));
    let fetcher = Arc::new(MockMediaFetcher::ok(
        vec![0, 0, 0, 24, b'f', b't', b'y', b'p'],
        "video/mp4",
    ));
    let extractor = Arc::new(MockThumbnailExtractor::returning(Some(
        stage2_cover.clone(),
    )));
    let embed_resolver = Arc::new(MockEmbedVideoResolver::ok(resolved_mp4_url));
    let og_fetcher = Arc::new(MockOgImageFetcher::ok(raw_og_jpeg.clone(), "image/jpeg"));
    let messenger = Arc::new(RecordingMessenger::default());

    let pipeline = RecipePipeline::new(
        repo.clone(),
        ai.clone(),
        fetcher.clone(),
        extractor.clone(),
        messenger.clone(),
        "https://magician.example.com".to_string(),
    )
    .with_embed_video_resolver(embed_resolver.clone())
    .with_og_image_fetcher(og_fetcher.clone());

    let rec1 = repo
        .create(Recipe::new_processing(
            "default",
            "解析中",
            Some("https://www.instagram.com/reel/EMBED_OK_1/".to_string()),
            None,
        ))
        .await
        .unwrap();

    pipeline
        .execute(PipelineJob {
            recipe_id: rec1.id,
            owner_id: "default".to_string(),
            caption: Some("とろとろ親子丼".to_string()),
            source_url: Some("https://www.instagram.com/reel/EMBED_OK_1/".to_string()),
            source_author: Some("@chef_demo".to_string()),
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: Some("ig-embed-1".to_string()),
        })
        .await;

    let saved1 = repo.get("default", rec1.id).await.unwrap().unwrap();
    assert_eq!(saved1.status, RecipeStatus::Ready);
    assert_eq!(saved1.title, "動画解析済み・極上親子丼");
    assert_eq!(saved1.cover_image.as_deref(), Some(stage2_cover.as_str()));
    assert_eq!(
        repo.transitions(),
        vec![
            RecipeStatus::Processing,
            RecipeStatus::Enriching,
            RecipeStatus::Ready
        ]
    );
    assert_eq!(
        *embed_resolver.seen_urls.lock().unwrap(),
        vec!["https://www.instagram.com/reel/EMBED_OK_1/".to_string()]
    );
    assert_eq!(
        *fetcher.fetched_urls.lock().unwrap(),
        vec![resolved_mp4_url.to_string()]
    );
    assert_eq!(*extractor.seen_hints.lock().unwrap(), vec![Some(18.5)]);
    assert!(
        og_fetcher.seen_urls.lock().unwrap().is_empty(),
        "OgImageFetcher must NOT be called when Stage 2 best-frame thumbnail succeeded"
    );
    let serialized = serde_json::to_string(&saved1).unwrap();
    assert!(!serialized.contains("fbcdn.net"));
    let replies = messenger.replies.lock().unwrap().clone();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].1, "動画解析済み・極上親子丼");

    // 2. EmbedVideoResolver returns None (e.g. image post or login redirect) ->
    //    Stage 1 draft preserved, OgImageFetcher fallback runs, Ready reached.
    let repo2 = Arc::new(InMemoryRecipeRepository::new());
    let og_on_none = Arc::new(MockOgImageFetcher::ok(raw_og_jpeg.clone(), "image/jpeg"));
    let messenger2 = Arc::new(RecordingMessenger::default());
    let p_none = RecipePipeline::new(
        repo2.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("Stage1仮レシピ保全", false))),
            None,
        )),
        Arc::new(MockMediaFetcher::err("must not be called")),
        Arc::new(MockThumbnailExtractor::returning(None)),
        messenger2.clone(),
        "https://magician.example.com".to_string(),
    )
    .with_embed_video_resolver(Arc::new(MockEmbedVideoResolver::none()))
    .with_og_image_fetcher(og_on_none.clone());

    let rec2 = repo2
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    p_none
        .execute(PipelineJob {
            recipe_id: rec2.id,
            owner_id: "default".to_string(),
            caption: Some("写真投稿レシピ".to_string()),
            source_url: Some("https://www.instagram.com/p/PHOTO_ONLY_1/".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: Some("ig-embed-2".to_string()),
        })
        .await;

    let saved2 = repo2.get("default", rec2.id).await.unwrap().unwrap();
    assert_eq!(saved2.status, RecipeStatus::Ready);
    assert_eq!(saved2.title, "Stage1仮レシピ保全");
    assert_eq!(
        saved2.cover_image.as_deref(),
        Some(expected_og_cover.as_str())
    );
    assert_eq!(
        *og_on_none.seen_urls.lock().unwrap(),
        vec!["https://www.instagram.com/p/PHOTO_ONLY_1/".to_string()]
    );
    assert_eq!(messenger2.replies.lock().unwrap().len(), 1);

    // 3. EmbedVideoResolver returns error, OR MP4 fetch fails (403 / non-video HTML), OR Stage 2 AI fails ->
    //    NEVER fails recipe; preserves Stage 1 draft + falls back to OgImageFetcher -> Ready.
    for (label, resolver, media_fetcher, stage2_ai) in [
        (
            "embed_resolver_error",
            Arc::new(MockEmbedVideoResolver::err("403 Forbidden")) as Arc<dyn EmbedVideoResolver>,
            Arc::new(MockMediaFetcher::err("unused")) as Arc<dyn MediaFetcher>,
            None,
        ),
        (
            "mp4_fetch_error",
            Arc::new(MockEmbedVideoResolver::ok(resolved_mp4_url)) as Arc<dyn EmbedVideoResolver>,
            Arc::new(MockMediaFetcher::err("403 expired or too large")) as Arc<dyn MediaFetcher>,
            Some(Ok(sample_extracted("unused", false))),
        ),
        (
            "mp4_returned_html",
            Arc::new(MockEmbedVideoResolver::ok(resolved_mp4_url)) as Arc<dyn EmbedVideoResolver>,
            Arc::new(MockMediaFetcher::ok(
                b"<html>login</html>".to_vec(),
                "text/html",
            )) as Arc<dyn MediaFetcher>,
            Some(Ok(sample_extracted("unused", false))),
        ),
        (
            "stage2_gemini_error",
            Arc::new(MockEmbedVideoResolver::ok(resolved_mp4_url)) as Arc<dyn EmbedVideoResolver>,
            Arc::new(MockMediaFetcher::ok(vec![1, 2, 3, 4], "video/mp4")) as Arc<dyn MediaFetcher>,
            Some(Err("Gemini timeout".to_string())),
        ),
    ] {
        let og_fb = Arc::new(MockOgImageFetcher::ok(raw_og_jpeg.clone(), "image/jpeg"));
        let p_fb = RecipePipeline::new(
            repo2.clone(),
            Arc::new(MockAiClient::new(
                Some(Ok(sample_extracted(&format!("Stage1保全:{label}"), false))),
                stage2_ai,
            )),
            media_fetcher,
            Arc::new(MockThumbnailExtractor::returning(None)),
            Arc::new(RecordingMessenger::default()),
            "https://magician.example.com".to_string(),
        )
        .with_embed_video_resolver(resolver)
        .with_og_image_fetcher(og_fb.clone());

        let rec = repo2
            .create(Recipe::new_processing("default", "解析中", None, None))
            .await
            .unwrap();
        p_fb.execute(PipelineJob {
            recipe_id: rec.id,
            owner_id: "default".to_string(),
            caption: Some("フォールバック確認".to_string()),
            source_url: Some(format!("https://www.instagram.com/reel/FB_{label}/")),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;

        let saved = repo2.get("default", rec.id).await.unwrap().unwrap();
        assert_eq!(saved.status, RecipeStatus::Ready, "failed case: {label}");
        assert_eq!(saved.title, format!("Stage1保全:{label}"));
        assert_eq!(
            saved.cover_image.as_deref(),
            Some(expected_og_cover.as_str()),
            "expected og:image fallback for {label}"
        );
        assert_eq!(og_fb.seen_urls.lock().unwrap().len(), 1);
    }

    // 4. Existing user-specified cover_image is preserved even when embed Stage 2 extracts a thumbnail.
    let rec_user = repo2
        .create(
            Recipe::new_processing("default", "手動写真あり", None, None)
                .with_cover_image(Some(user_cover.clone())),
        )
        .await
        .unwrap();
    let p_user = RecipePipeline::new(
        repo2.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("仮", false))),
            Some(Ok(sample_extracted("動画解析後も手動写真維持", false))),
        )),
        Arc::new(MockMediaFetcher::ok(vec![1, 2, 3], "video/mp4")),
        Arc::new(MockThumbnailExtractor::returning(Some(
            stage2_cover.clone(),
        ))),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_embed_video_resolver(Arc::new(MockEmbedVideoResolver::ok(resolved_mp4_url)));
    p_user
        .execute(PipelineJob {
            recipe_id: rec_user.id,
            owner_id: "default".to_string(),
            caption: Some("手動カバー維持".to_string()),
            source_url: Some("https://www.instagram.com/reel/USER_COVER_1/".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
    let saved_user = repo2.get("default", rec_user.id).await.unwrap().unwrap();
    assert_eq!(saved_user.status, RecipeStatus::Ready);
    assert_eq!(saved_user.title, "動画解析後も手動写真維持");
    assert_eq!(saved_user.cover_image.as_deref(), Some(user_cover.as_str()));

    // 5. AUTO_COVER_THUMBNAIL=false (NoopThumbnailExtractor + NoopOgImageFetcher) with embed resolver enabled:
    //    Stage 2 still enriches recipe accuracy from video, while cover_image remains None.
    let rec_no_thumb = repo2
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    let p_no_thumb = RecipePipeline::new(
        repo2.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("仮", false))),
            Some(Ok(sample_extracted("サムネ無効でも動画レシピ補強", false))),
        )),
        Arc::new(MockMediaFetcher::ok(vec![1, 2, 3], "video/mp4")),
        Arc::new(NoopThumbnailExtractor),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_embed_video_resolver(Arc::new(MockEmbedVideoResolver::ok(resolved_mp4_url)))
    .with_og_image_fetcher(Arc::new(NoopOgImageFetcher));
    p_no_thumb
        .execute(PipelineJob {
            recipe_id: rec_no_thumb.id,
            owner_id: "default".to_string(),
            caption: Some("リールURL".to_string()),
            source_url: Some("https://www.instagram.com/reel/NO_THUMB_1/".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
    let saved_no_thumb = repo2
        .get("default", rec_no_thumb.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved_no_thumb.status, RecipeStatus::Ready);
    assert_eq!(saved_no_thumb.title, "サムネ無効でも動画レシピ補強");
    assert_eq!(saved_no_thumb.cover_image, None);
}

#[tokio::test]
async fn pipeline_embed_video_real_ffmpeg_best_frame_extraction() {
    let probe = std::process::Command::new("ffmpeg")
        .arg("-version")
        .output();
    if !matches!(probe, Ok(out) if out.status.success()) {
        return;
    }

    let tmp_dir = std::env::temp_dir().join(format!("magician-embed-ffmpeg-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let video_path = tmp_dir.join("reel.mp4");
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=10:duration=3",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "mpeg4",
        ])
        .arg(&video_path)
        .status()
        .expect("ffmpeg should generate sample reel");
    assert!(status.success());
    let mp4_bytes = std::fs::read(&video_path).unwrap();
    assert!(!mp4_bytes.is_empty());

    let repo = Arc::new(InMemoryRecipeRepository::new());
    let mut stage2 = sample_extracted("実ffmpeg切り抜きレシピ", false);
    stage2.cover_timestamp_seconds = Some(1.5);
    let og_unused = Arc::new(MockOgImageFetcher::ok(
        b"\xff\xd8\xff\xe0unused-og".to_vec(),
        "image/jpeg",
    ));
    let pipeline = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("仮タイトル", false))),
            Some(Ok(stage2)),
        )),
        Arc::new(MockMediaFetcher::ok(mp4_bytes, "video/mp4")),
        Arc::new(FfmpegThumbnailExtractor::new().with_temp_dir(tmp_dir.clone())),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_embed_video_resolver(Arc::new(MockEmbedVideoResolver::ok(
        "https://instagram.fnrt1-1.fna.fbcdn.net/v/t50.2886-16/sample.mp4?oh=1&oe=2",
    )))
    .with_og_image_fetcher(og_unused.clone());

    let rec = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    pipeline
        .execute(PipelineJob {
            recipe_id: rec.id,
            owner_id: "default".to_string(),
            caption: Some("リール".to_string()),
            source_url: Some("https://www.instagram.com/reel/REAL_FFMPEG_1/".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;

    let saved = repo.get("default", rec.id).await.unwrap().unwrap();
    assert_eq!(saved.status, RecipeStatus::Ready);
    assert_eq!(saved.title, "実ffmpeg切り抜きレシピ");
    let cover = saved
        .cover_image
        .as_deref()
        .expect("real ffmpeg should extract a JPEG cover from embed MP4");
    assert!(cover.starts_with("data:image/jpeg;base64,"));
    assert!(validate_cover_image(cover).is_ok());
    assert!(og_unused.seen_urls.lock().unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn embed_video_review_regressions_ssrf_mime_parser_and_pipeline_edges() {
    use magician_backend::gemini::HttpMediaFetcher;

    // 1. build_instagram_embed_url rejects leading backslashes, control chars, and dot segments.
    for bypassed in [
        "https://www.instagram.com\\accounts\\..\\reel\\ABC123",
        "https://www.instagram.com/accounts/.\t./reel/ABC123/",
        "https://www.instagram.com/reel/ABC123\n/",
        "https://www.instagram.com/./reel/ABC123/",
    ] {
        assert_eq!(
            build_instagram_embed_url(bypassed),
            None,
            "expected None for {bypassed:?}"
        );
    }

    // 2. HttpMediaFetcher::fetch_embed_video blocks non-Meta CDN, non-443 port, and IP literals before network.
    let http_fetcher = HttpMediaFetcher::new(14 * 1024 * 1024).unwrap();
    for disallowed in [
        "https://evil.example.com/clip.mp4",
        "https://scontent.cdninstagram.com:8443/v/clip.mp4",
        "https://93.184.216.34/clip.mp4",
        "https://www.instagram.com/accounts/login/",
    ] {
        let err = http_fetcher
            .fetch_embed_video(disallowed)
            .await
            .expect_err("disallowed embed video URL must fail with SsrfBlocked");
        assert!(
            matches!(err, AiError::SsrfBlocked(_)),
            "expected SsrfBlocked for {disallowed}, got {err:?}"
        );
    }

    // 3. Parser edge cases: UTF-16 surrogate pairs, lone surrogates, control chars, and >8KiB skip.
    let valid_surrogate = r#"{"video_url":"https:\/\/scontent.cdninstagram.com\/v\/clip.mp4?emoji=\uD83C\uDF5C\u0026ok=1"}"#;
    let extracted_surrogate = extract_embed_video_url(valid_surrogate).unwrap();
    assert!(extracted_surrogate.contains("ok=1"));

    let lone_surrogates = r#"{"a":{"video_url":"https://scontent.cdninstagram.com/v/a.mp4?x=\uD83C"},"b":{"video_url":"https://scontent.cdninstagram.com/v/b.mp4?x=\uDF5C"}}"#;
    assert_eq!(extract_embed_video_url(lone_surrogates), None);

    let control_chars = r#"{"a":{"video_url":"https://scontent.cdninstagram.com/v/a.mp4?x=\u0000"},"b":{"video_url":"https://scontent.cdninstagram.com/v/b.mp4?x=\u000a"}}"#;
    assert_eq!(extract_embed_video_url(control_chars), None);

    let huge_padding = "a".repeat(9000);
    let oversized_then_valid = format!(
        r#"{{"first":{{"video_url":"https://scontent.cdninstagram.com/{huge_padding}"}},"second":{{"video_url":"https://scontent.cdninstagram.com/v/after_huge.mp4"}}}}"#
    );
    assert_eq!(
        extract_embed_video_url(&oversized_then_valid).as_deref(),
        Some("https://scontent.cdninstagram.com/v/after_huge.mp4")
    );

    let raw_og_jpeg = b"\xff\xd8\xff\xe0review-og-fallback".to_vec();
    let expected_og = encode_safe_image_data_url(&raw_og_jpeg).unwrap();
    let valid_mp4_url = "https://instagram.fnrt1-1.fna.fbcdn.net/v/t50.2886-16/ok.mp4?oh=1&oe=2";
    let repo = Arc::new(InMemoryRecipeRepository::new());

    // 4. Disallowed URL from custom EmbedVideoResolver is dropped before MediaFetcher; falls back to og:image.
    let unused_fetcher = Arc::new(MockMediaFetcher::err("must not be called"));
    let p_bad_url = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("不許可URL時Stage1保全", false))),
            None,
        )),
        unused_fetcher.clone(),
        Arc::new(MockThumbnailExtractor::returning(None)),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_embed_video_resolver(Arc::new(MockEmbedVideoResolver::ok(
        "https://evil.example.com/malicious.mp4",
    )))
    .with_og_image_fetcher(Arc::new(MockOgImageFetcher::ok(
        raw_og_jpeg.clone(),
        "image/jpeg",
    )));
    let rec_bad = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    p_bad_url
        .execute(PipelineJob {
            recipe_id: rec_bad.id,
            owner_id: "default".to_string(),
            caption: Some("キャプション".to_string()),
            source_url: Some("https://www.instagram.com/reel/BAD_URL_1/".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
    let saved_bad = repo.get("default", rec_bad.id).await.unwrap().unwrap();
    assert_eq!(saved_bad.status, RecipeStatus::Ready);
    assert_eq!(saved_bad.cover_image.as_deref(), Some(expected_og.as_str()));
    assert!(unused_fetcher.fetched_urls.lock().unwrap().is_empty());

    // 5. MIME whitelist rejects application/xml, image/jpeg, application/json; charset=utf-8,
    //    and unrecognized application/octet-stream, falling back cleanly to Stage 1 + og:image.
    for (label, bytes, mime) in [
        ("xml", b"<Error/>".to_vec(), "application/xml"),
        ("jpeg", b"\xff\xd8\xff\xe0img".to_vec(), "image/jpeg"),
        (
            "json_charset",
            b"{\"error\":true}".to_vec(),
            "application/json; charset=utf-8",
        ),
        (
            "bad_octet_stream",
            b"not-a-video-file".to_vec(),
            "application/octet-stream",
        ),
    ] {
        let p_mime = RecipePipeline::new(
            repo.clone(),
            Arc::new(MockAiClient::new(
                Some(Ok(sample_extracted(&format!("MIME保全:{label}"), false))),
                Some(Ok(sample_extracted("must not reach AI", false))),
            )),
            Arc::new(MockMediaFetcher::ok(bytes, mime)),
            Arc::new(MockThumbnailExtractor::returning(None)),
            Arc::new(RecordingMessenger::default()),
            "https://magician.example.com".to_string(),
        )
        .with_embed_video_resolver(Arc::new(MockEmbedVideoResolver::ok(valid_mp4_url)))
        .with_og_image_fetcher(Arc::new(MockOgImageFetcher::ok(
            raw_og_jpeg.clone(),
            "image/jpeg",
        )));
        let rec = repo
            .create(Recipe::new_processing("default", "解析中", None, None))
            .await
            .unwrap();
        p_mime
            .execute(PipelineJob {
                recipe_id: rec.id,
                owner_id: "default".to_string(),
                caption: Some("MIMEテスト".to_string()),
                source_url: Some(format!("https://www.instagram.com/reel/MIME_{label}/")),
                source_author: None,
                media_url: None,
                inline_media: None,
                reply_to_instagram_sender: None,
            })
            .await;
        let saved = repo.get("default", rec.id).await.unwrap().unwrap();
        assert_eq!(saved.status, RecipeStatus::Ready, "case {label}");
        assert_eq!(saved.title, format!("MIME保全:{label}"));
        assert_eq!(saved.cover_image.as_deref(), Some(expected_og.as_str()));
    }

    // 6. application/octet-stream with valid ISO-BMFF `ftyp` magic bytes normalizes to video/mp4 and runs Stage 2.
    let ftyp_mp4 = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00".to_vec();
    let ext_ftyp = Arc::new(MockThumbnailExtractor::returning(None));
    let og_on_s2_no_thumb = Arc::new(MockOgImageFetcher::ok(raw_og_jpeg.clone(), "image/jpeg"));
    let p_ftyp = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("仮", false))),
            Some(Ok(sample_extracted("octet-stream動画正規化成功", false))),
        )),
        Arc::new(MockMediaFetcher::ok(ftyp_mp4, "application/octet-stream")),
        ext_ftyp.clone(),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_embed_video_resolver(Arc::new(MockEmbedVideoResolver::ok(valid_mp4_url)))
    .with_og_image_fetcher(og_on_s2_no_thumb.clone());
    let rec_ftyp = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    p_ftyp
        .execute(PipelineJob {
            recipe_id: rec_ftyp.id,
            owner_id: "default".to_string(),
            caption: Some("動画".to_string()),
            source_url: Some("https://www.instagram.com/reel/FTYP_OK_1/".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
    let saved_ftyp = repo.get("default", rec_ftyp.id).await.unwrap().unwrap();
    assert_eq!(saved_ftyp.status, RecipeStatus::Ready);
    assert_eq!(saved_ftyp.title, "octet-stream動画正規化成功");
    assert_eq!(
        *ext_ftyp.seen_mimes.lock().unwrap(),
        vec!["video/mp4".to_string(), "image/jpeg".to_string()]
    );
    // Also confirms: when embed Stage 2 succeeds but ThumbnailExtractor returns None, og:image fallback populates cover!
    assert_eq!(
        saved_ftyp.cover_image.as_deref(),
        Some(expected_og.as_str())
    );
    assert_eq!(og_on_s2_no_thumb.seen_urls.lock().unwrap().len(), 1);

    // 7. Stage 1 failure + embed resolver None -> marks Failed with Stage 1 safe Japanese message.
    let p_s1_fail_none = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Err("Stage 1 upstream 500".to_string())),
            None,
        )),
        Arc::new(MockMediaFetcher::err("unused")),
        Arc::new(NoopThumbnailExtractor),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_embed_video_resolver(Arc::new(MockEmbedVideoResolver::none()));
    let rec_s1_fail = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    p_s1_fail_none
        .execute(PipelineJob {
            recipe_id: rec_s1_fail.id,
            owner_id: "default".to_string(),
            caption: Some("URLのみ".to_string()),
            source_url: Some("https://www.instagram.com/reel/S1_FAIL_NONE/".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
    let saved_s1_fail = repo.get("default", rec_s1_fail.id).await.unwrap().unwrap();
    assert_eq!(saved_s1_fail.status, RecipeStatus::Failed);
    assert!(saved_s1_fail
        .error_message
        .as_deref()
        .unwrap_or("")
        .contains("AIによるレシピ解析に失敗しました"));

    // 8. Stage 1 failure + embed resolver succeeds + Stage 2 succeeds -> recovers to Ready!
    let p_s1_fail_recover = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Err("Stage 1 transient error".to_string())),
            Some(Ok(sample_extracted("動画から救済成功", true))),
        )),
        Arc::new(MockMediaFetcher::ok(vec![0, 0, 0, 24], "video/mp4")),
        Arc::new(NoopThumbnailExtractor),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_embed_video_resolver(Arc::new(MockEmbedVideoResolver::ok(valid_mp4_url)));
    let rec_recover = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    p_s1_fail_recover
        .execute(PipelineJob {
            recipe_id: rec_recover.id,
            owner_id: "default".to_string(),
            caption: Some("URLのみ".to_string()),
            source_url: Some("https://www.instagram.com/reel/S1_RECOVER/".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
    let saved_recover = repo.get("default", rec_recover.id).await.unwrap().unwrap();
    assert_eq!(saved_recover.status, RecipeStatus::Ready);
    assert_eq!(saved_recover.title, "動画から救済成功");
}

// ---------------------------------------------------------------------------
// 10. Instagram embed UA & play-button-free EmbeddedMediaImage poster fallback
// ---------------------------------------------------------------------------

struct MockEmbedMediaResolver {
    result: Mutex<Result<ResolvedEmbedMedia, String>>,
    seen_urls: Mutex<Vec<String>>,
}

impl MockEmbedMediaResolver {
    fn resolved(video_url: Option<&str>, poster_url: Option<&str>) -> Self {
        Self {
            result: Mutex::new(Ok(ResolvedEmbedMedia {
                video_url: video_url.map(ToOwned::to_owned),
                poster_url: poster_url.map(ToOwned::to_owned),
            })),
            seen_urls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl EmbedVideoResolver for MockEmbedMediaResolver {
    async fn resolve_video_url(&self, source_url: &str) -> Result<Option<String>, AiError> {
        Ok(self.resolve_embed_media(source_url).await?.video_url)
    }

    async fn resolve_embed_media(&self, source_url: &str) -> Result<ResolvedEmbedMedia, AiError> {
        self.seen_urls.lock().unwrap().push(source_url.to_string());
        match self.result.lock().unwrap().clone() {
            Ok(media) => Ok(media),
            Err(msg) => Err(AiError::MediaFetch(msg)),
        }
    }
}

struct MockPosterAndOgFetcher {
    poster_response: Mutex<MockOgResult>,
    og_response: Mutex<MockOgResult>,
    seen_poster_urls: Mutex<Vec<String>>,
    seen_og_urls: Mutex<Vec<String>>,
}

impl MockPosterAndOgFetcher {
    fn new(poster_response: MockOgResult, og_response: MockOgResult) -> Self {
        Self {
            poster_response: Mutex::new(poster_response),
            og_response: Mutex::new(og_response),
            seen_poster_urls: Mutex::new(Vec::new()),
            seen_og_urls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl OgImageFetcher for MockPosterAndOgFetcher {
    async fn fetch_og_image(&self, source_url: &str) -> Result<Option<TemporaryMedia>, AiError> {
        self.seen_og_urls
            .lock()
            .unwrap()
            .push(source_url.to_string());
        match &*self.og_response.lock().unwrap() {
            MockOgResult::Media(media) => Ok(Some(media.clone())),
            MockOgResult::Empty => Ok(None),
            MockOgResult::Error(msg) => Err(AiError::MediaFetch(msg.clone())),
        }
    }

    async fn fetch_embed_poster_image(
        &self,
        poster_url: &str,
    ) -> Result<Option<TemporaryMedia>, AiError> {
        self.seen_poster_urls
            .lock()
            .unwrap()
            .push(poster_url.to_string());
        match &*self.poster_response.lock().unwrap() {
            MockOgResult::Media(media) => Ok(Some(media.clone())),
            MockOgResult::Empty => Ok(None),
            MockOgResult::Error(msg) => Err(AiError::MediaFetch(msg.clone())),
        }
    }
}

#[test]
fn embed_user_agent_and_extract_embed_poster_url_cases() {
    // 0. Embed resolver must use facebookexternalhit/1.1 so Instagram returns SSR embed HTML.
    assert_eq!(EMBED_USER_AGENT, "facebookexternalhit/1.1");

    // 1. Primary: <img class="EmbeddedMediaImage" src="..."> with &amp; HTML entity decoding.
    let img_class_first = r#"<html><body>
        <img class="EmbeddedMediaImage" src="https://scontent-nrt1-1.cdninstagram.com/v/t51.2885-15/clean_dish.jpg?stp=dst-jpg_e35&amp;_nc_ht=scontent-nrt1-1.cdninstagram.com&amp;oh=abc123" alt="cover">
    </body></html>"#;
    assert_eq!(
        extract_embed_poster_url(img_class_first).as_deref(),
        Some("https://scontent-nrt1-1.cdninstagram.com/v/t51.2885-15/clean_dish.jpg?stp=dst-jpg_e35&_nc_ht=scontent-nrt1-1.cdninstagram.com&oh=abc123")
    );

    // 2. Primary with reversed attribute order (src before class), extra classes, single quotes, numeric entities.
    let img_src_first = r#"<html><body>
        <IMG src='https://instagram.fnrt1-1.fna.fbcdn.net/v/t51.2885-15/dish_rev.jpg?a=1&#x26;b=2&#38;c=3' loading="lazy" class="EmbedFrame EmbeddedMediaImage MediaCover" />
    </body></html>"#;
    assert_eq!(
        extract_embed_poster_url(img_src_first).as_deref(),
        Some("https://instagram.fnrt1-1.fna.fbcdn.net/v/t51.2885-15/dish_rev.jpg?a=1&b=2&c=3")
    );

    // 3. EmbeddedMediaImage takes priority over earlier display_url in <script>.
    let both_present = r#"<html><head><script>
        window.__data = "{\"display_url\":\"https:\\/\\/scontent.cdninstagram.com\\/v\\/from_json.jpg\"}";
    </script></head><body>
        <img class="EmbeddedMediaImage" src="https://scontent.cdninstagram.com/v/from_img_tag.jpg?k=1&amp;v=2">
    </body></html>"#;
    assert_eq!(
        extract_embed_poster_url(both_present).as_deref(),
        Some("https://scontent.cdninstagram.com/v/from_img_tag.jpg?k=1&v=2")
    );

    // 4. Skips commented / script / style / other-tag-attr / partial-class-match / non-Meta-CDN <img> and picks valid one.
    let tricky_imgs = r#"<html><body>
        <!-- <img class="EmbeddedMediaImage" src="https://scontent.cdninstagram.com/v/commented.jpg"> -->
        <script>const x = '<img class="EmbeddedMediaImage" src="https://scontent.cdninstagram.com/v/in_script.jpg">';</script>
        <style>.a { content: '<img class="EmbeddedMediaImage" src="https://scontent.cdninstagram.com/v/in_style.jpg">'; }</style>
        <meta name="description" content='<img class="EmbeddedMediaImage" src="https://scontent.cdninstagram.com/v/in_meta_attr.jpg">'>
        <img class="FakeEmbeddedMediaImage" src="https://scontent.cdninstagram.com/v/partial.jpg">
        <img class="EmbeddedMediaImage" src="https://evil.example.com/blocked.jpg">
        <img class="EmbeddedMediaImage" src="">
        <img class="EmbeddedMediaImage" src="https://lookaside.fbsbx.com/ig_messaging_cdn/real_poster.jpg?ok=1">
    </body></html>"#;
    assert_eq!(
        extract_embed_poster_url(tricky_imgs).as_deref(),
        Some("https://lookaside.fbsbx.com/ig_messaging_cdn/real_poster.jpg?ok=1")
    );

    // 5. Fallback to JS-escaped and standard JSON display_url when no EmbeddedMediaImage <img> exists.
    let escaped_display_url = r#"<script>window.__additionalDataLoaded('extra', "{\"shortcode_media\":{\"display_url\":\"https:\\/\\/scontent-nrt1-1.cdninstagram.com\\/v\\/t51.2885-15\\/escaped.jpg?a=1\\u0026b=2\"}}");</script>"#;
    assert_eq!(
        extract_embed_poster_url(escaped_display_url).as_deref(),
        Some("https://scontent-nrt1-1.cdninstagram.com/v/t51.2885-15/escaped.jpg?a=1&b=2")
    );

    let plain_display_url = r#"{"items":[{"display_url":null},{"display_url":""},{"display_url":"https://evil.example.com/fake.jpg"},{"display_url":"https:\/\/scontent.cdninstagram.com\/v\/plain.jpg?x=1\u0026y=2"}]}"#;
    assert_eq!(
        extract_embed_poster_url(plain_display_url).as_deref(),
        Some("https://scontent.cdninstagram.com/v/plain.jpg?x=1&y=2")
    );

    // 6. Rejects non-Meta CDN hosts, HTTP, non-443 ports, credentials, and IP literals in both <img> and display_url.
    for disallowed in [
        "https://evil.example.com/poster.jpg",
        "https://cdninstagram.com.evil.com/poster.jpg",
        "https://notfbcdn.net/poster.jpg",
        "http://scontent.cdninstagram.com/v/insecure.jpg",
        "https://scontent.cdninstagram.com:8443/v/port.jpg",
        "https://user:pass@scontent.cdninstagram.com/v/cred.jpg",
        "https://127.0.0.1/v/local.jpg",
        "https://93.184.216.34/v/ip.jpg",
        "https://[::1]/v/ipv6.jpg",
        "https://localhost/v/local.jpg",
    ] {
        assert!(
            !is_allowed_embed_poster_url(disallowed),
            "expected disallowed poster URL: {disallowed}"
        );
        let img_html = format!(r#"<img class="EmbeddedMediaImage" src="{disallowed}">"#);
        assert_eq!(
            extract_embed_poster_url(&img_html),
            None,
            "expected None for <img> with {disallowed}"
        );
        let json_html = format!(r#"{{"display_url":"{disallowed}"}}"#);
        assert_eq!(
            extract_embed_poster_url(&json_html),
            None,
            "expected None for display_url with {disallowed}"
        );
    }

    // 7. Empty, truncated, malformed HTML, and tricky UTF-8 boundaries never panic.
    for broken in [
        "",
        "   ",
        "<html><body>no image</body></html>",
        "<img class=\"EmbeddedMediaImage\" src=\"https://scontent.cdninstagram.com/unterminated",
        "<!-- unterminated comment <img class=\"EmbeddedMediaImage\" src=\"https://scontent.cdninstagram.com/a.jpg\">",
        "<script>unterminated <img class=\"EmbeddedMediaImage\" src=\"https://scontent.cdninstagram.com/a.jpg\">",
        "日本語{\"display_url\":\"日本語\\あ",
        r#"{"display_url":"https://scontent.cdninstagram.com/a.jpg?x=\u0000"}"#,
        r#"{"display_url":"https://scontent.cdninstagram.com/a.jpg?x=\uD83C"}"#,
    ] {
        assert_eq!(
            extract_embed_poster_url(broken),
            None,
            "expected None for malformed input: {broken:?}"
        );
    }

    // 8. Oversized (>8KiB) display_url is safely skipped and subsequent valid display_url is extracted.
    let huge = "a".repeat(9000);
    let oversized_then_valid = format!(
        r#"{{"first":{{"display_url":"https://scontent.cdninstagram.com/{huge}.jpg"}},"second":{{"display_url":"https://scontent.cdninstagram.com/v/after_huge.jpg"}}}}"#
    );
    assert_eq!(
        extract_embed_poster_url(&oversized_then_valid).as_deref(),
        Some("https://scontent.cdninstagram.com/v/after_huge.jpg")
    );
}

#[tokio::test]
async fn http_og_image_fetcher_embed_poster_ssrf_guards() {
    let fetcher = HttpOgImageFetcher::new(5 * 1024 * 1024);
    assert!(fetcher.is_enabled());
    for disallowed in [
        "https://evil.example.com/poster.jpg",
        "http://scontent.cdninstagram.com/v/insecure.jpg",
        "https://scontent.cdninstagram.com:8443/v/port.jpg",
        "https://user:pass@scontent.cdninstagram.com/v/cred.jpg",
        "https://93.184.216.34/poster.jpg",
        "https://127.0.0.1/poster.jpg",
        "https://localhost/poster.jpg",
    ] {
        let err = fetcher
            .fetch_embed_poster_image(disallowed)
            .await
            .expect_err("disallowed embed poster URL must fail with SsrfBlocked");
        assert!(
            matches!(err, AiError::SsrfBlocked(_)),
            "expected SsrfBlocked for {disallowed}, got {err:?}"
        );
    }

    assert!(!NoopOgImageFetcher.is_enabled());
    assert!(NoopOgImageFetcher
        .fetch_embed_poster_image("https://scontent.cdninstagram.com/v/ok.jpg")
        .await
        .unwrap()
        .is_none());

    let resolver = HttpEmbedVideoResolver::new();
    let disallowed_resolved = resolver
        .resolve_embed_media("https://example.com/reel/EXTERNAL/")
        .await
        .unwrap();
    assert_eq!(disallowed_resolved, ResolvedEmbedMedia::default());
}

#[tokio::test]
async fn pipeline_embed_poster_fallback_priority_and_real_ffmpeg() {
    let raw_poster_jpeg = b"\xff\xd8\xff\xe0clean-embed-poster-no-play-button".to_vec();
    let expected_poster_cover = encode_safe_image_data_url(&raw_poster_jpeg).unwrap();
    let raw_og_jpeg = b"\xff\xd8\xff\xe0legacy-og-image-with-play-button".to_vec();
    let expected_og_cover = encode_safe_image_data_url(&raw_og_jpeg).unwrap();
    let valid_poster_url =
        "https://scontent-nrt1-1.cdninstagram.com/v/t51.2885-15/clean_poster.jpg?oh=1&oe=2";
    let valid_mp4_url =
        "https://instagram.fnrt1-1.fna.fbcdn.net/v/t50.2886-16/reel_demo.mp4?oh=abc&oe=123";

    let repo = Arc::new(InMemoryRecipeRepository::new());

    // 1. video_url=None + EmbeddedMediaImage poster_url present ->
    //    clean poster image is adopted BEFORE og:image, fetch_og_image is NOT called,
    //    and resolve_embed_media is called only ONCE (no duplicate embed HTML fetch).
    let resolver1 = Arc::new(MockEmbedMediaResolver::resolved(
        None,
        Some(valid_poster_url),
    ));
    let cover_fetcher1 = Arc::new(MockPosterAndOgFetcher::new(
        MockOgResult::Media(TemporaryMedia {
            bytes: raw_poster_jpeg.clone(),
            mime_type: "image/jpeg".to_string(),
        }),
        MockOgResult::Media(TemporaryMedia {
            bytes: raw_og_jpeg.clone(),
            mime_type: "image/jpeg".to_string(),
        }),
    ));
    let pipeline1 = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("埋め込み制限リールレシピ", false))),
            None,
        )),
        Arc::new(MockMediaFetcher::err(
            "must not be called without video_url",
        )),
        Arc::new(MockThumbnailExtractor::returning(None)),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_embed_video_resolver(resolver1.clone())
    .with_og_image_fetcher(cover_fetcher1.clone());

    let rec1 = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    pipeline1
        .execute(PipelineJob {
            recipe_id: rec1.id,
            owner_id: "default".to_string(),
            caption: Some("再生マーク無しポスター検証".to_string()),
            source_url: Some("https://www.instagram.com/reel/POSTER_ONLY_1/".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;

    let saved1 = repo.get("default", rec1.id).await.unwrap().unwrap();
    assert_eq!(saved1.status, RecipeStatus::Ready);
    assert_eq!(
        saved1.cover_image.as_deref(),
        Some(expected_poster_cover.as_str())
    );
    assert_eq!(resolver1.seen_urls.lock().unwrap().len(), 1);
    assert_eq!(
        *cover_fetcher1.seen_poster_urls.lock().unwrap(),
        vec![valid_poster_url.to_string()]
    );
    assert!(
        cover_fetcher1.seen_og_urls.lock().unwrap().is_empty(),
        "fetch_og_image must NOT be called when embed poster succeeded"
    );

    // 2. video_url present + Stage 2 fails (or thumbnail extraction returns None) + poster_url present ->
    //    falls back to clean embed poster without re-fetching embed HTML and without calling og:image.
    for (label, media_fetcher, stage2_ai) in [
        (
            "mp4_fetch_error",
            Arc::new(MockMediaFetcher::err("403 expired")) as Arc<dyn MediaFetcher>,
            Some(Ok(sample_extracted("unused", false))),
        ),
        (
            "stage2_thumb_none",
            Arc::new(MockMediaFetcher::ok(vec![0, 0, 0, 24], "video/mp4")) as Arc<dyn MediaFetcher>,
            Some(Ok(sample_extracted("動画解析成功・サムネ失敗", false))),
        ),
    ] {
        let resolver = Arc::new(MockEmbedMediaResolver::resolved(
            Some(valid_mp4_url),
            Some(valid_poster_url),
        ));
        let cover_fetcher = Arc::new(MockPosterAndOgFetcher::new(
            MockOgResult::Media(TemporaryMedia {
                bytes: raw_poster_jpeg.clone(),
                mime_type: "image/jpeg".to_string(),
            }),
            MockOgResult::Media(TemporaryMedia {
                bytes: raw_og_jpeg.clone(),
                mime_type: "image/jpeg".to_string(),
            }),
        ));
        let p = RecipePipeline::new(
            repo.clone(),
            Arc::new(MockAiClient::new(
                Some(Ok(sample_extracted(&format!("Stage1:{label}"), false))),
                stage2_ai,
            )),
            media_fetcher,
            Arc::new(MockThumbnailExtractor::returning(None)),
            Arc::new(RecordingMessenger::default()),
            "https://magician.example.com".to_string(),
        )
        .with_embed_video_resolver(resolver.clone())
        .with_og_image_fetcher(cover_fetcher.clone());

        let rec = repo
            .create(Recipe::new_processing("default", "解析中", None, None))
            .await
            .unwrap();
        p.execute(PipelineJob {
            recipe_id: rec.id,
            owner_id: "default".to_string(),
            caption: Some("動画失敗時ポスター優先".to_string()),
            source_url: Some(format!("https://www.instagram.com/reel/S2_POSTER_{label}/")),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;

        let saved = repo.get("default", rec.id).await.unwrap().unwrap();
        assert_eq!(saved.status, RecipeStatus::Ready, "case {label}");
        assert_eq!(
            saved.cover_image.as_deref(),
            Some(expected_poster_cover.as_str()),
            "expected clean embed poster for {label}"
        );
        assert_eq!(resolver.seen_urls.lock().unwrap().len(), 1);
        assert_eq!(cover_fetcher.seen_poster_urls.lock().unwrap().len(), 1);
        assert!(cover_fetcher.seen_og_urls.lock().unwrap().is_empty());
    }

    // 3. video_url=None + poster_url=None -> falls back to og:image.
    let cover_fetcher_og = Arc::new(MockPosterAndOgFetcher::new(
        MockOgResult::Empty,
        MockOgResult::Media(TemporaryMedia {
            bytes: raw_og_jpeg.clone(),
            mime_type: "image/jpeg".to_string(),
        }),
    ));
    let p_og = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("ポスター無しOGフォールバック", false))),
            None,
        )),
        Arc::new(MockMediaFetcher::err("unused")),
        Arc::new(MockThumbnailExtractor::returning(None)),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_embed_video_resolver(Arc::new(MockEmbedMediaResolver::resolved(None, None)))
    .with_og_image_fetcher(cover_fetcher_og.clone());

    let rec_og = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    p_og.execute(PipelineJob {
        recipe_id: rec_og.id,
        owner_id: "default".to_string(),
        caption: Some("OGフォールバック".to_string()),
        source_url: Some("https://www.instagram.com/reel/NO_POSTER_1/".to_string()),
        source_author: None,
        media_url: None,
        inline_media: None,
        reply_to_instagram_sender: None,
    })
    .await;

    let saved_og = repo.get("default", rec_og.id).await.unwrap().unwrap();
    assert_eq!(saved_og.status, RecipeStatus::Ready);
    assert_eq!(
        saved_og.cover_image.as_deref(),
        Some(expected_og_cover.as_str())
    );
    assert!(cover_fetcher_og.seen_poster_urls.lock().unwrap().is_empty());
    assert_eq!(cover_fetcher_og.seen_og_urls.lock().unwrap().len(), 1);

    // 4. Poster download error OR disallowed poster URL from custom resolver -> falls back to og:image.
    for (label, poster_url, poster_res, expect_poster_called) in [
        (
            "poster_fetch_err",
            valid_poster_url,
            MockOgResult::Error("CDN 403".to_string()),
            true,
        ),
        (
            "poster_disallowed_url",
            "https://evil.example.com/steal.jpg",
            MockOgResult::Media(TemporaryMedia {
                bytes: raw_poster_jpeg.clone(),
                mime_type: "image/jpeg".to_string(),
            }),
            false,
        ),
    ] {
        let cf = Arc::new(MockPosterAndOgFetcher::new(
            poster_res,
            MockOgResult::Media(TemporaryMedia {
                bytes: raw_og_jpeg.clone(),
                mime_type: "image/jpeg".to_string(),
            }),
        ));
        let p = RecipePipeline::new(
            repo.clone(),
            Arc::new(MockAiClient::new(
                Some(Ok(sample_extracted(&format!("Fallback:{label}"), false))),
                None,
            )),
            Arc::new(MockMediaFetcher::err("unused")),
            Arc::new(MockThumbnailExtractor::returning(None)),
            Arc::new(RecordingMessenger::default()),
            "https://magician.example.com".to_string(),
        )
        .with_embed_video_resolver(Arc::new(MockEmbedMediaResolver::resolved(
            None,
            Some(poster_url),
        )))
        .with_og_image_fetcher(cf.clone());

        let rec = repo
            .create(Recipe::new_processing("default", "解析中", None, None))
            .await
            .unwrap();
        p.execute(PipelineJob {
            recipe_id: rec.id,
            owner_id: "default".to_string(),
            caption: Some("エラー時OGフォールバック".to_string()),
            source_url: Some(format!("https://www.instagram.com/reel/P_ERR_{label}/")),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;

        let saved = repo.get("default", rec.id).await.unwrap().unwrap();
        assert_eq!(saved.status, RecipeStatus::Ready, "case {label}");
        assert_eq!(
            saved.cover_image.as_deref(),
            Some(expected_og_cover.as_str()),
            "expected og:image fallback for {label}"
        );
        assert_eq!(
            !cf.seen_poster_urls.lock().unwrap().is_empty(),
            expect_poster_called,
            "unexpected poster call state for {label}"
        );
        assert_eq!(cf.seen_og_urls.lock().unwrap().len(), 1);
    }

    // 5. AUTO_COVER_THUMBNAIL=false (NoopThumbnailExtractor + NoopOgImageFetcher) keeps cover_image=None
    //    even when embed resolver returns a poster_url.
    let rec_disabled = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    let p_disabled = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("サムネ無効時ポスター非取得", false))),
            None,
        )),
        Arc::new(MockMediaFetcher::err("unused")),
        Arc::new(NoopThumbnailExtractor),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_embed_video_resolver(Arc::new(MockEmbedMediaResolver::resolved(
        None,
        Some(valid_poster_url),
    )))
    .with_og_image_fetcher(Arc::new(NoopOgImageFetcher));
    p_disabled
        .execute(PipelineJob {
            recipe_id: rec_disabled.id,
            owner_id: "default".to_string(),
            caption: Some("サムネ無効".to_string()),
            source_url: Some("https://www.instagram.com/reel/NO_AUTO_POSTER/".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
    let saved_disabled = repo.get("default", rec_disabled.id).await.unwrap().unwrap();
    assert_eq!(saved_disabled.status, RecipeStatus::Ready);
    assert_eq!(saved_disabled.cover_image, None);

    // 6. User-specified cover_image is never overwritten by embed poster fallback.
    let user_cover = format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0user-uploaded-photo")
    );
    let rec_user = repo
        .create(
            Recipe::new_processing("default", "解析中", None, None)
                .with_cover_image(Some(user_cover.clone())),
        )
        .await
        .unwrap();
    pipeline1
        .execute(PipelineJob {
            recipe_id: rec_user.id,
            owner_id: "default".to_string(),
            caption: Some("手動写真維持".to_string()),
            source_url: Some("https://www.instagram.com/reel/USER_PHOTO_POSTER/".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
    let saved_user = repo.get("default", rec_user.id).await.unwrap().unwrap();
    assert_eq!(saved_user.status, RecipeStatus::Ready);
    assert_eq!(saved_user.cover_image.as_deref(), Some(user_cover.as_str()));

    // 7. When BOTH video_url and poster_url are resolved AND Stage 2 succeeds with a cover frame,
    //    Stage 2 best-frame takes priority: neither poster fetch nor og:image fetch is called.
    let stage2_best_frame = format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0stage2-best-frame-wins")
    );
    let cf_unused_both = Arc::new(MockPosterAndOgFetcher::new(
        MockOgResult::Media(TemporaryMedia {
            bytes: raw_poster_jpeg.clone(),
            mime_type: "image/jpeg".to_string(),
        }),
        MockOgResult::Media(TemporaryMedia {
            bytes: raw_og_jpeg.clone(),
            mime_type: "image/jpeg".to_string(),
        }),
    ));
    let p_both = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("仮", false))),
            Some(Ok(sample_extracted("動画完成カット優先", false))),
        )),
        Arc::new(MockMediaFetcher::ok(vec![0, 0, 0, 24], "video/mp4")),
        Arc::new(MockThumbnailExtractor::returning(Some(
            stage2_best_frame.clone(),
        ))),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_embed_video_resolver(Arc::new(MockEmbedMediaResolver::resolved(
        Some(valid_mp4_url),
        Some(valid_poster_url),
    )))
    .with_og_image_fetcher(cf_unused_both.clone());
    let rec_both = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    p_both
        .execute(PipelineJob {
            recipe_id: rec_both.id,
            owner_id: "default".to_string(),
            caption: Some("動画＋ポスター両方あり".to_string()),
            source_url: Some("https://www.instagram.com/reel/BOTH_S2_WINS/".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
    let saved_both = repo.get("default", rec_both.id).await.unwrap().unwrap();
    assert_eq!(saved_both.status, RecipeStatus::Ready);
    assert_eq!(
        saved_both.cover_image.as_deref(),
        Some(stage2_best_frame.as_str())
    );
    assert!(cf_unused_both.seen_poster_urls.lock().unwrap().is_empty());
    assert!(cf_unused_both.seen_og_urls.lock().unwrap().is_empty());

    // 8. Poster fetch returning Ok(None) (e.g. non-image magic bytes) OR oversized raw bytes that
    //    cannot be encoded both fall back cleanly to og:image.
    let mut oversized_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0];
    oversized_jpeg.resize(MAX_COVER_IMAGE_LEN, 0xAB);
    for (label, poster_res) in [
        ("poster_ok_none", MockOgResult::Empty),
        (
            "poster_oversized_unencoded",
            MockOgResult::Media(TemporaryMedia {
                bytes: oversized_jpeg,
                mime_type: "image/jpeg".to_string(),
            }),
        ),
    ] {
        let cf = Arc::new(MockPosterAndOgFetcher::new(
            poster_res,
            MockOgResult::Media(TemporaryMedia {
                bytes: raw_og_jpeg.clone(),
                mime_type: "image/jpeg".to_string(),
            }),
        ));
        let p = RecipePipeline::new(
            repo.clone(),
            Arc::new(MockAiClient::new(
                Some(Ok(sample_extracted(&format!("Fallback:{label}"), false))),
                None,
            )),
            Arc::new(MockMediaFetcher::err("unused")),
            Arc::new(MockThumbnailExtractor::returning(None)),
            Arc::new(RecordingMessenger::default()),
            "https://magician.example.com".to_string(),
        )
        .with_embed_video_resolver(Arc::new(MockEmbedMediaResolver::resolved(
            None,
            Some(valid_poster_url),
        )))
        .with_og_image_fetcher(cf.clone());

        let rec = repo
            .create(Recipe::new_processing("default", "解析中", None, None))
            .await
            .unwrap();
        p.execute(PipelineJob {
            recipe_id: rec.id,
            owner_id: "default".to_string(),
            caption: Some("ポスター空・サイズ超過時OGフォールバック".to_string()),
            source_url: Some(format!("https://www.instagram.com/reel/P_FB_{label}/")),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
        let saved = repo.get("default", rec.id).await.unwrap().unwrap();
        assert_eq!(saved.status, RecipeStatus::Ready, "case {label}");
        assert_eq!(
            saved.cover_image.as_deref(),
            Some(expected_og_cover.as_str()),
            "expected og:image fallback for {label}"
        );
        assert_eq!(cf.seen_poster_urls.lock().unwrap().len(), 1);
        assert_eq!(cf.seen_og_urls.lock().unwrap().len(), 1);
    }

    // 9. Direct media_url fails Stage 2 -> lazily resolves embed poster once when OgImageFetcher is enabled,
    //    and skips embed resolution entirely when OgImageFetcher is disabled (AUTO_COVER_THUMBNAIL=false).
    let lazy_resolver = Arc::new(MockEmbedMediaResolver::resolved(
        None,
        Some(valid_poster_url),
    ));
    let lazy_cf = Arc::new(MockPosterAndOgFetcher::new(
        MockOgResult::Media(TemporaryMedia {
            bytes: raw_poster_jpeg.clone(),
            mime_type: "image/jpeg".to_string(),
        }),
        MockOgResult::Media(TemporaryMedia {
            bytes: raw_og_jpeg.clone(),
            mime_type: "image/jpeg".to_string(),
        }),
    ));
    let p_lazy = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted(
                "DM添付失敗時の遅延ポスター解決",
                false,
            ))),
            Some(Ok(sample_extracted("unused", false))),
        )),
        Arc::new(MockMediaFetcher::err("direct media expired")),
        Arc::new(MockThumbnailExtractor::returning(None)),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_embed_video_resolver(lazy_resolver.clone())
    .with_og_image_fetcher(lazy_cf.clone());
    let rec_lazy = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    p_lazy
        .execute(PipelineJob {
            recipe_id: rec_lazy.id,
            owner_id: "default".to_string(),
            caption: Some("DM直接メディア期限切れ".to_string()),
            source_url: Some("https://www.instagram.com/reel/LAZY_DIRECT_1/".to_string()),
            source_author: None,
            media_url: Some("https://lookaside.fbsbx.com/expired.mp4".to_string()),
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
    let saved_lazy = repo.get("default", rec_lazy.id).await.unwrap().unwrap();
    assert_eq!(saved_lazy.status, RecipeStatus::Ready);
    assert_eq!(
        saved_lazy.cover_image.as_deref(),
        Some(expected_poster_cover.as_str())
    );
    assert_eq!(lazy_resolver.seen_urls.lock().unwrap().len(), 1);
    assert_eq!(lazy_cf.seen_poster_urls.lock().unwrap().len(), 1);
    assert!(lazy_cf.seen_og_urls.lock().unwrap().is_empty());

    let unused_lazy_resolver = Arc::new(MockEmbedMediaResolver::resolved(
        None,
        Some(valid_poster_url),
    ));
    let p_lazy_disabled = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("サムネ無効DM失敗", false))),
            Some(Ok(sample_extracted("unused", false))),
        )),
        Arc::new(MockMediaFetcher::err("direct media expired")),
        Arc::new(NoopThumbnailExtractor),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_embed_video_resolver(unused_lazy_resolver.clone())
    .with_og_image_fetcher(Arc::new(NoopOgImageFetcher));
    let rec_lazy_off = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    p_lazy_disabled
        .execute(PipelineJob {
            recipe_id: rec_lazy_off.id,
            owner_id: "default".to_string(),
            caption: Some("サムネ無効DM失敗".to_string()),
            source_url: Some("https://www.instagram.com/reel/LAZY_DIRECT_OFF/".to_string()),
            source_author: None,
            media_url: Some("https://lookaside.fbsbx.com/expired.mp4".to_string()),
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;
    let saved_lazy_off = repo.get("default", rec_lazy_off.id).await.unwrap().unwrap();
    assert_eq!(saved_lazy_off.status, RecipeStatus::Ready);
    assert_eq!(saved_lazy_off.cover_image, None);
    assert!(
        unused_lazy_resolver.seen_urls.lock().unwrap().is_empty(),
        "embed resolver must NOT be called lazily when OgImageFetcher is disabled"
    );

    // 10. Real ffmpeg compresses an embed poster PNG into a lightweight JPEG data URL.
    let probe = std::process::Command::new("ffmpeg")
        .arg("-version")
        .output();
    if !matches!(probe, Ok(out) if out.status.success()) {
        eprintln!(
            "skipping real ffmpeg poster compression sub-assertion: ffmpeg binary not available"
        );
        return;
    }

    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let tmp_dir = TempDirGuard(
        std::env::temp_dir().join(format!("magician-poster-ffmpeg-{}", Uuid::new_v4())),
    );
    std::fs::create_dir_all(&tmp_dir.0).unwrap();
    let png_path = tmp_dir.0.join("poster.png");
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x480:rate=1:duration=1",
            "-frames:v",
            "1",
        ])
        .arg(&png_path)
        .status()
        .expect("ffmpeg should generate sample poster PNG");
    assert!(status.success());
    let png_bytes = std::fs::read(&png_path).unwrap();
    assert!(!png_bytes.is_empty());

    let cf_real = Arc::new(MockPosterAndOgFetcher::new(
        MockOgResult::Media(TemporaryMedia {
            bytes: png_bytes,
            mime_type: "image/png".to_string(),
        }),
        MockOgResult::Media(TemporaryMedia {
            bytes: raw_og_jpeg,
            mime_type: "image/jpeg".to_string(),
        }),
    ));
    let p_real = RecipePipeline::new(
        repo.clone(),
        Arc::new(MockAiClient::new(
            Some(Ok(sample_extracted("実ffmpegポスター圧縮レシピ", false))),
            None,
        )),
        Arc::new(MockMediaFetcher::err("unused")),
        Arc::new(FfmpegThumbnailExtractor::new().with_temp_dir(tmp_dir.0.clone())),
        Arc::new(RecordingMessenger::default()),
        "https://magician.example.com".to_string(),
    )
    .with_embed_video_resolver(Arc::new(MockEmbedMediaResolver::resolved(
        None,
        Some(valid_poster_url),
    )))
    .with_og_image_fetcher(cf_real.clone());

    let rec_real = repo
        .create(Recipe::new_processing("default", "解析中", None, None))
        .await
        .unwrap();
    p_real
        .execute(PipelineJob {
            recipe_id: rec_real.id,
            owner_id: "default".to_string(),
            caption: Some("ポスター圧縮".to_string()),
            source_url: Some("https://www.instagram.com/reel/REAL_POSTER_FFMPEG/".to_string()),
            source_author: None,
            media_url: None,
            inline_media: None,
            reply_to_instagram_sender: None,
        })
        .await;

    let saved_real = repo.get("default", rec_real.id).await.unwrap().unwrap();
    assert_eq!(saved_real.status, RecipeStatus::Ready);
    let cover = saved_real
        .cover_image
        .as_deref()
        .expect("real ffmpeg should compress poster PNG to JPEG cover");
    assert!(cover.starts_with("data:image/jpeg;base64,"));
    assert!(validate_cover_image(cover).is_ok());
    assert_eq!(cf_real.seen_poster_urls.lock().unwrap().len(), 1);
    assert!(cf_real.seen_og_urls.lock().unwrap().is_empty());
}
