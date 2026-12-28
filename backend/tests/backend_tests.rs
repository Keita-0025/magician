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
    ExtractedRecipe, Ingredient, Recipe, RecipeFilter, RecipePatch, RecipeStatus, RecipeStep,
};
use magician_backend::gemini::{
    is_blocked_ip, parse_and_validate_gemini_response, validate_media_url, AiError, GeminiClient,
    MediaEnrichmentRequest, MediaFetcher, RecipeAiClient, TemporaryMedia, TextExtractionRequest,
};
use magician_backend::instagram::{
    parse_webhook_payload, verify_signature, verify_webhook_token, InstagramMessenger, MediaKind,
    ParsedInstagramEvent, SignatureError,
};
use magician_backend::pipeline::{
    DispatchError, InProcessDispatcher, JobDispatcher, PipelineJob, RecipePipeline,
};
use magician_backend::rate_limit::{extract_client_ip, SlidingWindowLimiter};
use magician_backend::repository::{InMemoryRecipeRepository, RecipeRepository, RepoError};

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

    async fn list(&self, owner_id: &str, filter: &RecipeFilter) -> Result<Vec<Recipe>, RepoError> {
        self.inner.list(owner_id, filter).await
    }

    async fn update_extraction(
        &self,
        owner_id: &str,
        id: Uuid,
        extracted: ExtractedRecipe,
        status: RecipeStatus,
    ) -> Result<Option<Recipe>, RepoError> {
        self.transitions.lock().unwrap().push(status);
        self.inner
            .update_extraction(owner_id, id, extracted, status)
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
        config,
    });
    (app, repo, dispatcher)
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

    // Setting cover_image on r2 and running update_extraction preserves cover_image in Postgres.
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
            RecipeStatus::Ready,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        extracted_r2.cover_image.as_deref(),
        Some(sample_jpeg_data_url.as_str())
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

    // Run the full Stage 1 + Stage 2 pipeline on the queued webhook job and verify cover_image remains None.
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
