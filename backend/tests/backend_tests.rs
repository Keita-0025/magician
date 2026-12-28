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
use magician_backend::config::AppConfig;
use magician_backend::domain::{
    validate_cover_image, ExtractedRecipe, Ingredient, Recipe, RecipeFilter, RecipePatch,
    RecipeStatus, RecipeStep, ValidationError, MAX_COVER_IMAGE_CHARS,
};
use magician_backend::gemini::{
    is_blocked_ip, parse_and_validate_gemini_response, validate_media_url, AiError,
    MediaEnrichmentRequest, MediaFetcher, RecipeAiClient, TemporaryMedia, TextExtractionRequest,
};
use magician_backend::instagram::{
    parse_webhook_payload, verify_signature, verify_webhook_token, InstagramMessenger, MediaKind,
    ParsedInstagramEvent, SignatureError,
};
use magician_backend::pipeline::{
    DispatchError, InProcessDispatcher, JobDispatcher, PipelineJob, RecipePipeline,
};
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
    assert!(failed
        .error_message
        .as_deref()
        .is_some_and(|m| m.contains("Stage 1 failed") && m.contains("Stage 2 failed")));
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
        .with_cover_image(Some("  https://cdn.example.com/ramen.jpg  ".to_string()));
    r1.summary = "濃厚味噌スープ".to_string();
    r1.tags = vec!["麺類".to_string(), "夜食".to_string()];
    r1.cook_time_minutes = Some(15);
    r1.status = RecipeStatus::Ready;
    let r1 = pg_repo.create(r1).await.expect("pg create r1");
    assert_eq!(
        r1.cover_image.as_deref(),
        Some("https://cdn.example.com/ramen.jpg")
    );

    // Invalid cover_image is rejected at the PgRecipeRepository::create boundary.
    let bad_cover = Recipe::new_processing(&owner_a, "不正カバー", None, None)
        .with_cover_image(Some("javascript:alert(1)".to_string()));
    assert!(matches!(
        pg_repo.create(bad_cover).await,
        Err(RepoError::Validation(ValidationError::InvalidCoverImage))
    ));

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
    assert_eq!(r2.cover_image, None);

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
    assert_eq!(
        by_tag[0].cover_image.as_deref(),
        Some("https://cdn.example.com/ramen.jpg")
    );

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

    // Patch omitting cover_image preserves existing cover_image & refreshes updated_at.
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
        Some("https://cdn.example.com/ramen.jpg")
    );
    assert!(patched.updated_at >= r1.updated_at);

    // Patch updating cover_image stores normalized data URL.
    let webp_b64 = BASE64_STANDARD.encode(b"RIFF\x00\x00\x00\x00WEBP");
    let expected_webp = format!("data:image/webp;base64,{webp_b64}");
    let updated_cover = pg_repo
        .patch(
            &owner_a,
            r1.id,
            RecipePatch {
                cover_image: Some(Some(format!("DATA:IMAGE/WEBP;BASE64,{webp_b64}"))),
                ..RecipePatch::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        updated_cover.cover_image.as_deref(),
        Some(expected_webp.as_str())
    );

    // update_extraction MUST preserve existing cover_image on PostgreSQL.
    let extracted_pg = pg_repo
        .update_extraction(
            &owner_a,
            r1.id,
            sample_extracted("抽出更新後PG味噌ラーメン", false),
            RecipeStatus::Ready,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(extracted_pg.title, "抽出更新後PG味噌ラーメン");
    assert_eq!(
        extracted_pg.cover_image.as_deref(),
        Some(expected_webp.as_str())
    );

    // Patch clearing cover_image with Some(None) sets NULL in PostgreSQL.
    let cleared = pg_repo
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
    assert_eq!(cleared.cover_image, None);
    let reloaded = pg_repo.get(&owner_a, r1.id).await.unwrap().unwrap();
    assert_eq!(reloaded.cover_image, None);

    // Cross-owner delete returns false; owner delete removes rows cleanly.
    assert!(!pg_repo.delete(&owner_a, r_b.id).await.unwrap());
    assert!(pg_repo.delete(&owner_a, r1.id).await.unwrap());
    assert!(pg_repo.delete(&owner_a, r2.id).await.unwrap());
    assert!(pg_repo.delete(&owner_b, r_b.id).await.unwrap());
    assert!(pg_repo.get(&owner_a, r1.id).await.unwrap().is_none());
}

// ---------------------------------------------------------------------------
// 7. cover_image validation, API, persistence, and Instagram regression tests
// ---------------------------------------------------------------------------

#[test]
fn validate_cover_image_accepts_valid_and_rejects_unsafe_or_oversized() {
    let jpeg_b64 = BASE64_STANDARD.encode(b"\xff\xd8\xff\xe0");
    let png_b64 = BASE64_STANDARD.encode(b"\x89PNG\r\n\x1a\n");
    let webp_b64 = BASE64_STANDARD.encode(b"RIFF\x10\x00\x00\x00WEBP");

    // Valid https URLs (trimmed & scheme/host normalized).
    assert_eq!(
        validate_cover_image("  https://cdn.example.com/recipes/dish.jpg?v=1  "),
        Ok("https://cdn.example.com/recipes/dish.jpg?v=1".to_string())
    );
    assert_eq!(
        validate_cover_image("HTTPS://CDN.EXAMPLE.COM/Dish.JPG"),
        Ok("https://cdn.example.com/Dish.JPG".to_string())
    );

    // Valid base64 data URLs with case-insensitive header normalization.
    assert_eq!(
        validate_cover_image(&format!("  DATA:IMAGE/JPEG;BASE64,{jpeg_b64}  ")),
        Ok(format!("data:image/jpeg;base64,{jpeg_b64}"))
    );
    assert_eq!(
        validate_cover_image(&format!("Data:Image/Png;Base64,{png_b64}")),
        Ok(format!("data:image/png;base64,{png_b64}"))
    );
    assert_eq!(
        validate_cover_image(&format!("data:image/webp;base64,{webp_b64}")),
        Ok(format!("data:image/webp;base64,{webp_b64}"))
    );

    // Exact MAX_COVER_IMAGE_CHARS boundary passes, +1 fails with CoverImageTooLarge.
    let base_url = "https://cdn.example.com/";
    let exact_max_url = format!(
        "{base_url}{}",
        "a".repeat(MAX_COVER_IMAGE_CHARS - base_url.len())
    );
    assert_eq!(exact_max_url.chars().count(), MAX_COVER_IMAGE_CHARS);
    assert!(validate_cover_image(&exact_max_url).is_ok());

    let over_max_url = format!("{exact_max_url}a");
    assert_eq!(
        validate_cover_image(&over_max_url),
        Err(ValidationError::CoverImageTooLarge)
    );

    // Dangerous schemes, credentials, control chars, disallowed MIME types, and bad base64 fail.
    let invalid_cases = [
        "",
        "   ",
        "http://cdn.example.com/dish.jpg",
        "javascript:alert(1)",
        "ftp://cdn.example.com/dish.jpg",
        "https://user:pass@cdn.example.com/dish.jpg",
        "https://user@cdn.example.com/dish.jpg",
        "https://:pass@cdn.example.com/dish.jpg",
        "https://",
        "https:///no-host.jpg",
        "https://cdn.example.com/dish\n.jpg",
        "https://cdn.example.com/\tdish.jpg",
        "https://cdn.example.com/dish\x00.jpg",
        "data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=",
        "data:text/html;base64,PHNjcmlwdD48L3NjcmlwdD4=",
        "data:image/png,raw-not-base64",
        "data:image/jpeg;base64,",
        "data:image/png;base64,!!!not-base64!!!",
        "data:image/png;base64,iVBOR w0KG",
        "data:image/jpeg;base64,====",
        "relative/path/dish.jpg",
    ];
    for raw in invalid_cases {
        assert_eq!(
            validate_cover_image(raw),
            Err(ValidationError::InvalidCoverImage),
            "expected InvalidCoverImage for: {raw:?}"
        );
    }
}

#[tokio::test]
async fn ingest_recipe_cover_image_validation_and_persistence() {
    let (app, repo, _dispatcher) = make_test_app();

    // 1. Valid https cover_image is accepted and persisted.
    let resp = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("x-owner-id", "alice")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "caption": "自家製ジェノベーゼ",
                        "cover_image": "  https://cdn.example.com/genovese.jpg  "
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let created_https = read_json(resp).await;
    assert_eq!(
        created_https["cover_image"],
        "https://cdn.example.com/genovese.jpg"
    );

    // 2. Valid data:image/{jpeg,png,webp};base64,... cover_image values are accepted & normalized.
    let payload_b64 = BASE64_STANDARD.encode(b"\x89PNGcoverdata");
    for (input_prefix, expected_prefix) in [
        ("DATA:IMAGE/JPEG;BASE64,", "data:image/jpeg;base64,"),
        ("data:image/png;base64,", "data:image/png;base64,"),
        ("Data:Image/WebP;Base64,", "data:image/webp;base64,"),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::post("/api/recipes/ingest")
                    .header("x-owner-id", "alice")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "caption": "カバー画像テスト料理",
                            "cover_image": format!("{input_prefix}{payload_b64}")
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let body = read_json(resp).await;
        assert_eq!(
            body["cover_image"],
            format!("{expected_prefix}{payload_b64}")
        );
    }

    // 3. Explicit `"cover_image": null` is accepted and persisted as None.
    let resp = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("x-owner-id", "alice")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "caption": "カバーなし明示テスト料理",
                        "cover_image": null
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let created_null = read_json(resp).await;
    assert!(created_null["cover_image"].is_null());
    let created_null_id = Uuid::parse_str(created_null["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        repo.get("alice", created_null_id)
            .await
            .unwrap()
            .unwrap()
            .cover_image,
        None
    );

    // 4. cover_image alone (without caption/source_url/media_url/image_base64) still returns 400.
    let resp = app
        .clone()
        .oneshot(
            Request::post("/api/recipes/ingest")
                .header("x-owner-id", "alice")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "cover_image": "https://cdn.example.com/only-cover.jpg" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 5. Dangerous, malformed, empty, and oversized cover_image values return 400.
    let oversized = format!(
        "data:image/jpeg;base64,{}",
        "A".repeat(MAX_COVER_IMAGE_CHARS)
    );
    for bad_cover in [
        "javascript:alert(1)",
        "http://cdn.example.com/insecure.jpg",
        "data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=",
        "data:image/png;base64,***not-base64***",
        "",
        "   ",
        oversized.as_str(),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::post("/api/recipes/ingest")
                    .header("x-owner-id", "alice")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "caption": "不正カバーテスト",
                            "cover_image": bad_cover
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for cover_image={bad_cover:?}"
        );
    }

    // 6. Direct InMemoryRecipeRepository::create boundary also rejects invalid cover_image.
    let invalid_recipe = Recipe::new_processing("alice", "直接作成テスト", None, None)
        .with_cover_image(Some("http://insecure.example.com/a.jpg".to_string()));
    assert!(matches!(
        repo.create(invalid_recipe).await,
        Err(RepoError::Validation(ValidationError::InvalidCoverImage))
    ));
}

#[tokio::test]
async fn patch_recipe_cover_image_preserve_set_clear_and_reject() {
    let (app, repo, _) = make_test_app();

    let created = repo
        .create(
            Recipe::new_processing("alice", "ビーフシチュー", None, None)
                .with_cover_image(Some("https://cdn.example.com/stew-v1.jpg".to_string())),
        )
        .await
        .unwrap();

    // 1. Omitting cover_image preserves existing value.
    let resp = app
        .clone()
        .oneshot(
            Request::patch(format!("/api/recipes/{}", created.id))
                .header("x-owner-id", "alice")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"memo":"赤ワイン少し多め"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = read_json(resp).await;
    assert_eq!(body["memo"], "赤ワイン少し多め");
    assert_eq!(body["cover_image"], "https://cdn.example.com/stew-v1.jpg");

    // 2. Setting a new valid cover_image updates & normalizes it.
    let png_b64 = BASE64_STANDARD.encode(b"\x89PNGnewcover");
    let resp = app
        .clone()
        .oneshot(
            Request::patch(format!("/api/recipes/{}", created.id))
                .header("x-owner-id", "alice")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "cover_image": format!("  DATA:IMAGE/PNG;BASE64,{png_b64}  ")
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = read_json(resp).await;
    let expected_png = format!("data:image/png;base64,{png_b64}");
    assert_eq!(body["cover_image"], expected_png);

    // 3. Rejecting dangerous/malformed/oversized cover_image returns 400 and leaves stored value intact.
    let oversized = format!(
        "https://cdn.example.com/{}",
        "x".repeat(MAX_COVER_IMAGE_CHARS)
    );
    for bad_cover in [
        "javascript:alert(1)",
        "http://cdn.example.com/stew.jpg",
        "data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=",
        "data:image/webp;base64,not valid base64",
        "",
        oversized.as_str(),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::patch(format!("/api/recipes/{}", created.id))
                    .header("x-owner-id", "alice")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "cover_image": bad_cover }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 on PATCH cover_image={bad_cover:?}"
        );
    }

    let still_intact = repo.get("alice", created.id).await.unwrap().unwrap();
    assert_eq!(
        still_intact.cover_image.as_deref(),
        Some(expected_png.as_str())
    );

    // 4. Clearing with explicit JSON null removes cover_image.
    let resp = app
        .oneshot(
            Request::patch(format!("/api/recipes/{}", created.id))
                .header("x-owner-id", "alice")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"cover_image":null}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = read_json(resp).await;
    assert!(body["cover_image"].is_null());
    assert_eq!(
        repo.get("alice", created.id)
            .await
            .unwrap()
            .unwrap()
            .cover_image,
        None
    );
}

#[tokio::test]
async fn update_extraction_preserves_manual_cover_image_through_pipeline() {
    let repo = Arc::new(InMemoryRecipeRepository::new());
    let ai = Arc::new(MockAiClient::new(
        Some(Ok(sample_extracted("手動カバー下書きパスタ", false))),
        Some(Ok(sample_extracted("手動カバー完成パスタ", false))),
    ));
    let fetcher = Arc::new(MockMediaFetcher::ok(vec![1, 2, 3], "image/jpeg"));
    let messenger = Arc::new(RecordingMessenger::default());

    let pipeline = RecipePipeline::new(
        repo.clone(),
        ai,
        fetcher,
        messenger,
        "https://magician.example.com".to_string(),
    );

    let cover = "https://cdn.example.com/user-uploaded-cover.jpg";
    let recipe = repo
        .create(
            Recipe::new_processing("alice", "解析中", None, None)
                .with_cover_image(Some(cover.to_string())),
        )
        .await
        .unwrap();

    pipeline
        .execute(PipelineJob {
            recipe_id: recipe.id,
            owner_id: "alice".to_string(),
            caption: Some("にんにくとオリーブオイルのパスタ".to_string()),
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

    let final_recipe = repo.get("alice", recipe.id).await.unwrap().unwrap();
    assert_eq!(final_recipe.status, RecipeStatus::Ready);
    assert_eq!(final_recipe.title, "手動カバー完成パスタ");
    assert_eq!(final_recipe.cover_image.as_deref(), Some(cover));
}

#[tokio::test]
async fn instagram_webhook_image_and_reel_never_persist_cover_image_through_pipeline() {
    let repo = Arc::new(InMemoryRecipeRepository::new());
    let ai = Arc::new(MockAiClient::new(
        Some(Ok(sample_extracted("IGステージ1レシピ", false))),
        Some(Ok(sample_extracted("IGステージ2完成レシピ", false))),
    ));
    let fetcher = Arc::new(MockMediaFetcher::ok(
        vec![0xFF, 0xD8, 0xFF, 0xD9],
        "image/jpeg",
    ));
    let messenger = Arc::new(RecordingMessenger::default());
    let pipeline = Arc::new(RecipePipeline::new(
        repo.clone(),
        ai,
        fetcher.clone(),
        messenger,
        "https://magician.example.com".to_string(),
    ));
    let dispatcher = Arc::new(InProcessDispatcher::new(pipeline, 4));
    let config = Arc::new(AppConfig {
        instagram_app_secret: Some("ig-regression-secret".to_string()),
        default_owner_id: "default".to_string(),
        ..AppConfig::default()
    });
    let app = build_router(AppState {
        repo: repo.clone(),
        dispatcher: dispatcher.clone(),
        config,
    });

    let payload = json!({
        "object": "instagram",
        "entry": [{
            "messaging": [
                {
                    "sender": { "id": "ig_sender_img" },
                    "message": {
                        "mid": "m_ig_img_1",
                        "text": "写真レシピメモ",
                        "attachments": [{
                            "type": "image",
                            "payload": {
                                "url": "https://scontent.cdninstagram.com/v/ephemeral-dish.jpg"
                            }
                        }]
                    }
                },
                {
                    "sender": { "id": "ig_sender_reel" },
                    "message": {
                        "mid": "m_ig_reel_1",
                        "attachments": [{
                            "type": "ig_reel",
                            "payload": {
                                "url": "https://lookaside.fbsbx.com/ig_messaging_cdn/ephemeral-reel.mp4",
                                "permalink": "https://www.instagram.com/reel/EPHEMERAL1/",
                                "title": "10分リールパスタ"
                            }
                        }]
                    }
                }
            ]
        }]
    });
    let raw_bytes = serde_json::to_vec(&payload).unwrap();
    let sig = sign_body("ig-regression-secret", &raw_bytes);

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
        json!({ "status": "accepted", "queued": 2 })
    );

    // Wait for both webhook pipeline jobs to complete fully (Stage 1 + Stage 2).
    assert_eq!(dispatcher.drain(Duration::from_secs(5)).await, 0);

    let stored = repo
        .list("default", &RecipeFilter::default())
        .await
        .unwrap();
    assert_eq!(stored.len(), 2);

    for recipe in &stored {
        assert_eq!(recipe.status, RecipeStatus::Ready);
        assert_eq!(
            recipe.cover_image, None,
            "Instagram webhook recipes must never persist cover_image"
        );
        let serialized = serde_json::to_string(recipe).unwrap();
        assert!(!serialized.contains("scontent.cdninstagram.com"));
        assert!(!serialized.contains("lookaside.fbsbx.com"));
    }

    // Confirm Stage 2 did ephemerally fetch both CDN URLs without persisting them.
    let fetched = fetcher.fetched_urls.lock().unwrap().clone();
    assert_eq!(fetched.len(), 2);
}
