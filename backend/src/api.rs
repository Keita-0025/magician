use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::trace::TraceLayer;
use tracing::{error, info, warn};
use url::{Origin, Url};
use uuid::Uuid;

use crate::config::AppConfig;
use crate::domain::{validate_cover_image, Recipe, RecipeFilter, RecipePatch};
use crate::gemini::TemporaryMedia;
use crate::instagram::{
    parse_webhook_payload, verify_signature, verify_webhook_token, ParsedInstagramEvent,
};
use crate::pipeline::{JobDispatcher, PipelineJob};
use crate::repository::{RecipeRepository, RepoError};

const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;
const OWNER_ID_HEADER: &str = "x-owner-id";
const SIGNATURE_HEADER: &str = "x-hub-signature-256";

#[derive(Clone)]
pub struct AppState {
    pub repo: Arc<dyn RecipeRepository>,
    pub dispatcher: Arc<dyn JobDispatcher>,
    pub config: Arc<AppConfig>,
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: msg.into(),
        }
    }

    pub fn unauthorized(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: msg.into(),
        }
    }

    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            message: msg.into(),
        }
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: msg.into(),
        }
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            message: msg.into(),
        }
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: msg.into(),
        }
    }
}

impl From<RepoError> for ApiError {
    fn from(err: RepoError) -> Self {
        match err {
            RepoError::Validation(v) => Self::bad_request(v.to_string()),
            RepoError::Conflict(msg) => Self::conflict(msg),
            other => {
                error!(error = %other, "repository operation failed");
                Self::internal("internal storage error")
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Json(json!({ "error": self.message }));
        (self.status, body).into_response()
    }
}

pub fn build_router(state: AppState) -> Router {
    let cors = build_cors_layer(&state.config.allowed_origins, &state.config.app_base_url);

    let recipe_routes = Router::new()
        .route("/api/recipes", get(list_recipes))
        .route("/api/recipes/ingest", post(ingest_recipe))
        .route(
            "/api/recipes/{id}",
            get(get_recipe).patch(patch_recipe).delete(delete_recipe),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_api_auth,
        ));

    Router::new()
        .route("/healthz", get(healthz))
        .route(
            "/api/webhook/instagram",
            get(instagram_webhook_verify).post(instagram_webhook_receive),
        )
        .merge(recipe_routes)
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .layer(RequestBodyLimitLayer::new(MAX_REQUEST_BODY_BYTES))
        .layer(CompressionLayer::new())
        .layer(cors)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn require_api_auth(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    if let Some(expected) = state.config.api_auth_token.as_deref() {
        let provided = request
            .headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|raw| {
                let (scheme, token) = raw.trim().split_once(' ')?;
                if scheme.eq_ignore_ascii_case("bearer") {
                    Some(token.trim())
                } else {
                    None
                }
            })
            .filter(|t| !t.is_empty())
            .ok_or_else(|| ApiError::unauthorized("missing or invalid authorization token"))?;

        if !verify_webhook_token(expected, provided) {
            return Err(ApiError::unauthorized("invalid authorization token"));
        }
    }

    Ok(next.run(request).await)
}

fn origin_from_base_url(app_base_url: &str) -> Option<HeaderValue> {
    let parsed = Url::parse(app_base_url).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    match parsed.origin() {
        Origin::Tuple(_, _, _) => {
            let serialized = parsed.origin().ascii_serialization();
            HeaderValue::from_str(&serialized).ok()
        }
        Origin::Opaque(_) => None,
    }
}

fn build_cors_layer(allowed_origins: &[String], app_base_url: &str) -> CorsLayer {
    let allow_origin = if allowed_origins.iter().any(|o| o.trim() == "*") {
        AllowOrigin::any()
    } else if !allowed_origins.is_empty() {
        let parsed: Vec<HeaderValue> = allowed_origins
            .iter()
            .map(|origin| origin.trim())
            .filter(|origin| !origin.is_empty())
            .filter_map(|origin| HeaderValue::from_str(origin).ok())
            .collect();
        AllowOrigin::list(parsed)
    } else if let Some(base_origin) = origin_from_base_url(app_base_url) {
        AllowOrigin::list(vec![base_origin])
    } else {
        AllowOrigin::list(Vec::<HeaderValue>::new())
    };

    CorsLayer::new()
        .allow_origin(allow_origin)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            CONTENT_TYPE,
            AUTHORIZATION,
            ACCEPT,
            HeaderName::from_static(OWNER_ID_HEADER),
        ])
        .expose_headers([CONTENT_TYPE])
}

fn extract_owner_id(headers: &HeaderMap, config: &AppConfig) -> String {
    headers
        .get(OWNER_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| config.default_owner_id.clone())
}

async fn healthz() -> impl IntoResponse {
    Json(json!({ "status": "ok" }))
}

#[derive(Debug, Deserialize)]
struct WebhookVerifyQuery {
    #[serde(rename = "hub.mode")]
    mode: Option<String>,
    #[serde(rename = "hub.verify_token")]
    verify_token: Option<String>,
    #[serde(rename = "hub.challenge")]
    challenge: Option<String>,
}

async fn instagram_webhook_verify(
    State(state): State<AppState>,
    Query(query): Query<WebhookVerifyQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let expected_token = state
        .config
        .instagram_verify_token
        .as_deref()
        .unwrap_or_default();

    let mode_ok = query.mode.as_deref() == Some("subscribe");
    let token_ok = query
        .verify_token
        .as_deref()
        .is_some_and(|provided| verify_webhook_token(expected_token, provided));

    match (mode_ok, token_ok, query.challenge) {
        (true, true, Some(challenge)) => Ok((
            StatusCode::OK,
            [(CONTENT_TYPE, "text/plain; charset=utf-8")],
            challenge,
        )),
        _ => Err(ApiError::forbidden("webhook verification failed")),
    }
}

async fn instagram_webhook_receive(
    State(state): State<AppState>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Result<impl IntoResponse, ApiError> {
    let app_secret = state
        .config
        .instagram_app_secret
        .as_deref()
        .unwrap_or_default();
    let signature = headers.get(SIGNATURE_HEADER).and_then(|v| v.to_str().ok());

    if let Err(err) = verify_signature(app_secret, &raw_body, signature) {
        warn!(reason = %err, "rejected Instagram webhook with invalid signature");
        return Err(ApiError::unauthorized("invalid webhook signature"));
    }

    let events = parse_webhook_payload(&raw_body)
        .map_err(|e| ApiError::bad_request(format!("malformed webhook payload: {e}")))?;

    let mut queued: usize = 0;

    for event in events {
        match event {
            ParsedInstagramEvent::Unsupported { sender_id, mid } => {
                info!(
                    sender_id,
                    mid = mid.as_deref().unwrap_or(""),
                    "skipping unsupported Instagram message attachment"
                );
            }
            ParsedInstagramEvent::Message(msg) => {
                let owner_id = state
                    .config
                    .instagram_owner_id
                    .clone()
                    .unwrap_or_else(|| format!("ig:{}", msg.sender_id));

                let source_mid = clean_opt(msg.mid);
                if let Some(ref mid) = source_mid {
                    if let Some(existing_id) =
                        state.repo.find_by_source_message_id(&owner_id, mid).await?
                    {
                        info!(
                            owner_id,
                            mid,
                            existing_recipe_id = %existing_id,
                            "skipping duplicate Instagram webhook message"
                        );
                        continue;
                    }
                }

                let placeholder_title = derive_placeholder_title(msg.caption.as_deref());
                let recipe = Recipe::new_processing(
                    owner_id.clone(),
                    placeholder_title,
                    msg.source_url.clone(),
                    msg.source_author.clone(),
                )
                .with_source_message_id(source_mid);

                let created = match state.repo.create(recipe).await {
                    Ok(created) => created,
                    Err(RepoError::DuplicateSourceMessage(mid)) => {
                        info!(
                            owner_id,
                            mid,
                            "skipping concurrently-inserted duplicate Instagram webhook message"
                        );
                        continue;
                    }
                    Err(err) => return Err(err.into()),
                };

                let job = PipelineJob {
                    recipe_id: created.id,
                    owner_id: owner_id.clone(),
                    caption: msg.caption,
                    source_url: msg.source_url,
                    source_author: msg.source_author,
                    media_url: msg.media_url,
                    inline_media: None,
                    reply_to_instagram_sender: Some(msg.sender_id),
                };

                if let Err(err) = state.dispatcher.dispatch(job).await {
                    error!(
                        recipe_id = %created.id,
                        error = %err,
                        "failed to dispatch Instagram webhook recipe job"
                    );
                    let _ = state
                        .repo
                        .mark_failed(&owner_id, created.id, err.to_string())
                        .await;
                } else {
                    queued += 1;
                }
            }
        }
    }

    Ok((
        StatusCode::OK,
        Json(json!({
            "status": "accepted",
            "queued": queued
        })),
    ))
}

#[derive(Debug, Serialize)]
struct RecipeListResponse {
    recipes: Vec<Recipe>,
    server_time: DateTime<Utc>,
}

async fn list_recipes(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(filter): Query<RecipeFilter>,
) -> Result<impl IntoResponse, ApiError> {
    let owner_id = extract_owner_id(&headers, &state.config);
    let server_time = state.repo.server_time().await?;
    let recipes = state.repo.list(&owner_id, &filter).await?;

    Ok(Json(RecipeListResponse {
        recipes,
        server_time,
    }))
}

async fn get_recipe(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, ApiError> {
    let owner_id = extract_owner_id(&headers, &state.config);
    let recipe = state
        .repo
        .get(&owner_id, id)
        .await?
        .ok_or_else(|| ApiError::not_found("recipe not found"))?;

    Ok(Json(recipe))
}

#[derive(Debug, Deserialize)]
struct IngestRecipeRequest {
    caption: Option<String>,
    source_url: Option<String>,
    source_author: Option<String>,
    image_base64: Option<String>,
    image_mime_type: Option<String>,
    media_url: Option<String>,
    cover_image: Option<String>,
}

async fn ingest_recipe(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<IngestRecipeRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let caption = clean_opt(payload.caption);
    let source_url = clean_opt(payload.source_url);
    let source_author = clean_opt(payload.source_author);
    let media_url = clean_opt(payload.media_url);
    let image_base64 = clean_opt(payload.image_base64);
    let cover_image = match payload.cover_image.as_deref() {
        Some(raw) => {
            Some(validate_cover_image(raw).map_err(|e| ApiError::bad_request(e.to_string()))?)
        }
        None => None,
    };

    if caption.is_none() && source_url.is_none() && media_url.is_none() && image_base64.is_none() {
        return Err(ApiError::bad_request(
            "at least one of caption, source_url, media_url, or image_base64 is required",
        ));
    }

    let inline_media = match image_base64 {
        Some(raw) => Some(decode_base64_media(
            &raw,
            payload.image_mime_type.as_deref(),
            state.config.media_max_bytes,
        )?),
        None => None,
    };

    let owner_id = extract_owner_id(&headers, &state.config);
    let placeholder_title = derive_placeholder_title(caption.as_deref());
    let recipe = Recipe::new_processing(
        owner_id.clone(),
        placeholder_title,
        source_url.clone(),
        source_author.clone(),
    )
    .with_cover_image(cover_image);
    let created = state.repo.create(recipe).await?;

    let job = PipelineJob {
        recipe_id: created.id,
        owner_id: owner_id.clone(),
        caption,
        source_url,
        source_author,
        media_url,
        inline_media,
        reply_to_instagram_sender: None,
    };

    if let Err(err) = state.dispatcher.dispatch(job).await {
        error!(recipe_id = %created.id, error = %err, "failed to dispatch ingest job");
        let _ = state
            .repo
            .mark_failed(&owner_id, created.id, err.to_string())
            .await;
        return Err(ApiError::internal("failed to queue recipe extraction job"));
    }

    Ok((StatusCode::ACCEPTED, Json(created)))
}

async fn patch_recipe(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(patch): Json<RecipePatch>,
) -> Result<impl IntoResponse, ApiError> {
    let owner_id = extract_owner_id(&headers, &state.config);
    let updated = state
        .repo
        .patch(&owner_id, id, patch)
        .await?
        .ok_or_else(|| ApiError::not_found("recipe not found"))?;

    Ok(Json(updated))
}

async fn delete_recipe(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, ApiError> {
    let owner_id = extract_owner_id(&headers, &state.config);
    let deleted = state.repo.delete(&owner_id, id).await?;
    if !deleted {
        return Err(ApiError::not_found("recipe not found"));
    }

    Ok(StatusCode::NO_CONTENT)
}

fn decode_base64_media(
    raw: &str,
    explicit_mime: Option<&str>,
    max_bytes: usize,
) -> Result<TemporaryMedia, ApiError> {
    let (detected_mime, b64_part) = if let Some(rest) = raw.strip_prefix("data:") {
        let Some((meta, data)) = rest.split_once(',') else {
            return Err(ApiError::bad_request(
                "invalid data URL format in image_base64",
            ));
        };
        let mime = meta
            .split(';')
            .next()
            .map(str::trim)
            .filter(|m| !m.is_empty());
        (mime, data)
    } else {
        (None, raw)
    };

    let compact: String = b64_part.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return Err(ApiError::bad_request("image_base64 must not be empty"));
    }

    let bytes = BASE64_STANDARD
        .decode(compact)
        .map_err(|e| ApiError::bad_request(format!("invalid image_base64 encoding: {e}")))?;

    if bytes.is_empty() {
        return Err(ApiError::bad_request("decoded image_base64 is empty"));
    }
    if bytes.len() > max_bytes {
        return Err(ApiError::bad_request(format!(
            "decoded media exceeds maximum size of {max_bytes} bytes"
        )));
    }

    let mime_type = explicit_mime
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .or(detected_mime)
        .unwrap_or("image/jpeg")
        .to_string();

    Ok(TemporaryMedia { bytes, mime_type })
}

fn clean_opt(val: Option<String>) -> Option<String> {
    val.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn derive_placeholder_title(caption: Option<&str>) -> String {
    let Some(text) = caption else {
        return "レシピを解析中...".to_string();
    };
    let first_line = text.lines().map(str::trim).find(|line| {
        !line.is_empty() && !line.starts_with("http://") && !line.starts_with("https://")
    });

    match first_line {
        Some(line) => {
            let truncated: String = line.chars().take(36).collect();
            if line.chars().count() > 36 {
                format!("{truncated}…")
            } else {
                truncated
            }
        }
        None => "レシピを解析中...".to_string(),
    }
}
