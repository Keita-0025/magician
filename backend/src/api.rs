use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRef, Path, Query, Request, State};
use axum::http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER};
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

use crate::auth::{issue_session_token, verify_bearer_credentials};
use crate::config::AppConfig;
use crate::dedup::{build_manual_ingest_dedup_keys, build_webhook_dedup_keys};
use crate::domain::{validate_cover_image, Recipe, RecipeFilter, RecipePatch};
use crate::gemini::TemporaryMedia;
use crate::instagram::{
    parse_webhook_payload, verify_signature, verify_webhook_token, InstagramMessenger,
    ParsedInstagramEvent,
};
use crate::pipeline::{JobDispatcher, PipelineJob};
use crate::rate_limit::{extract_client_ip, retry_after_seconds, ApiRateLimiters};
use crate::repository::{RecipeRepository, RepoError};

const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;
const OWNER_ID_HEADER: &str = "x-owner-id";
const SIGNATURE_HEADER: &str = "x-hub-signature-256";
const DUPLICATE_HEADER: &str = "x-recipe-duplicate";
const DUPLICATE_REPLY_TIMEOUT_SECS: u64 = 5;

#[derive(Clone)]
pub struct AppState {
    pub repo: Arc<dyn RecipeRepository>,
    pub dispatcher: Arc<dyn JobDispatcher>,
    pub messenger: Arc<dyn InstagramMessenger>,
    pub config: Arc<AppConfig>,
}

#[derive(Clone)]
struct RouterState {
    app: AppState,
    rate_limiters: Arc<ApiRateLimiters>,
}

impl FromRef<RouterState> for AppState {
    fn from_ref(state: &RouterState) -> Self {
        state.app.clone()
    }
}

impl FromRef<RouterState> for Arc<ApiRateLimiters> {
    fn from_ref(state: &RouterState) -> Self {
        Arc::clone(&state.rate_limiters)
    }
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
    retry_after_secs: Option<u64>,
}

impl ApiError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: msg.into(),
            retry_after_secs: None,
        }
    }

    pub fn unauthorized(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: msg.into(),
            retry_after_secs: None,
        }
    }

    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            message: msg.into(),
            retry_after_secs: None,
        }
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: msg.into(),
            retry_after_secs: None,
        }
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            message: msg.into(),
            retry_after_secs: None,
        }
    }

    pub fn too_many_requests(msg: impl Into<String>, retry_after_secs: u64) -> Self {
        Self {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: msg.into(),
            retry_after_secs: Some(retry_after_secs.max(1)),
        }
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: msg.into(),
            retry_after_secs: None,
        }
    }
}

impl From<RepoError> for ApiError {
    fn from(err: RepoError) -> Self {
        match err {
            RepoError::Validation(v) => Self::bad_request(v.to_string()),
            RepoError::Conflict(msg) => Self::conflict(msg),
            RepoError::DuplicateRecipe => Self::conflict("duplicate recipe"),
            other => {
                error!(error = %other, "repository operation failed");
                Self::internal("internal storage error")
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut resp = (self.status, Json(json!({ "error": self.message }))).into_response();
        if let Some(secs) = self.retry_after_secs {
            if let Ok(val) = HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut().insert(RETRY_AFTER, val);
            }
        }
        resp
    }
}

const MAX_AUTH_LOGIN_BODY_BYTES: usize = 4 * 1024;

pub fn build_router(state: AppState) -> Router {
    build_router_with_rate_limiters(state, Arc::new(ApiRateLimiters::default()))
}

pub fn build_router_with_rate_limiters(
    state: AppState,
    rate_limiters: Arc<ApiRateLimiters>,
) -> Router {
    let cors = build_cors_layer(&state.config.allowed_origins, &state.config.app_base_url);
    let router_state = RouterState {
        app: state,
        rate_limiters,
    };

    let auth_login_route = Router::new()
        .route("/api/auth/login", post(auth_login))
        .layer(DefaultBodyLimit::max(MAX_AUTH_LOGIN_BODY_BYTES))
        .layer(RequestBodyLimitLayer::new(MAX_AUTH_LOGIN_BODY_BYTES));

    let auth_status_route = Router::new()
        .route("/api/auth/status", get(auth_status))
        .route_layer(middleware::from_fn_with_state(
            router_state.clone(),
            rate_limit_recipe_api,
        ));

    let ingest_route = Router::new()
        .route("/api/recipes/ingest", post(ingest_recipe))
        .route_layer(middleware::from_fn_with_state(
            router_state.clone(),
            require_api_auth,
        ))
        .route_layer(middleware::from_fn_with_state(
            router_state.clone(),
            rate_limit_recipe_ingest,
        ));

    let recipe_routes = Router::new()
        .route("/api/recipes", get(list_recipes))
        .route(
            "/api/recipes/{id}",
            get(get_recipe).patch(patch_recipe).delete(delete_recipe),
        )
        .route_layer(middleware::from_fn_with_state(
            router_state.clone(),
            require_api_auth,
        ))
        .route_layer(middleware::from_fn_with_state(
            router_state.clone(),
            rate_limit_recipe_api,
        ));

    Router::new()
        .route("/healthz", get(healthz))
        .merge(auth_login_route)
        .merge(auth_status_route)
        .route(
            "/api/webhook/instagram",
            get(instagram_webhook_verify).post(instagram_webhook_receive),
        )
        .merge(ingest_route)
        .merge(recipe_routes)
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .layer(RequestBodyLimitLayer::new(MAX_REQUEST_BODY_BYTES))
        .layer(CompressionLayer::new())
        .layer(cors)
        .layer(TraceLayer::new_for_http())
        .with_state(router_state)
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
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
}

fn client_ip_from_request(request: &Request) -> String {
    let connect_ip = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip());
    extract_client_ip(request.headers(), connect_ip)
}

async fn rate_limit_recipe_ingest(
    State(limiters): State<Arc<ApiRateLimiters>>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let client_ip = client_ip_from_request(&request);
    if let Err(retry_after) = limiters
        .recipe_ingest
        .check_and_record(&client_ip, Instant::now())
    {
        let retry_secs = retry_after_seconds(retry_after);
        warn!(
            client_ip,
            retry_after_secs = retry_secs,
            "rate limit exceeded for recipe ingest"
        );
        return Err(ApiError::too_many_requests(
            "too many recipe ingest requests",
            retry_secs,
        ));
    }

    Ok(next.run(request).await)
}

async fn rate_limit_recipe_api(
    State(limiters): State<Arc<ApiRateLimiters>>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let client_ip = client_ip_from_request(&request);
    if let Err(retry_after) = limiters
        .recipe_api
        .check_and_record(&client_ip, Instant::now())
    {
        let retry_secs = retry_after_seconds(retry_after);
        warn!(
            client_ip,
            retry_after_secs = retry_secs,
            "rate limit exceeded for recipe API"
        );
        return Err(ApiError::too_many_requests("too many requests", retry_secs));
    }

    Ok(next.run(request).await)
}

async fn require_api_auth(
    State(state): State<RouterState>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    if let Some(expected) = state.app.config.api_auth_token.as_deref() {
        let provided = extract_bearer_token(request.headers())
            .ok_or_else(|| ApiError::unauthorized("missing or invalid authorization token"))?;

        let client_ip = client_ip_from_request(&request);
        let now_instant = Instant::now();
        if let Err(retry_after) = state
            .rate_limiters
            .login_failures
            .check_only(&client_ip, now_instant)
        {
            let retry_secs = retry_after_seconds(retry_after);
            warn!(
                client_ip,
                retry_after_secs = retry_secs,
                "blocked API request due to auth brute-force lockout"
            );
            return Err(ApiError::too_many_requests(
                "too many failed authentication attempts",
                retry_secs,
            ));
        }

        if !verify_bearer_credentials(expected, provided, Utc::now().timestamp()) {
            state
                .rate_limiters
                .login_failures
                .record(&client_ip, now_instant);
            return Err(ApiError::unauthorized("invalid authorization token"));
        }
    }

    Ok(next.run(request).await)
}

#[derive(Debug, Deserialize)]
struct AuthLoginRequest {
    passcode: String,
}

#[derive(Debug, Serialize)]
struct AuthLoginResponse {
    auth_required: bool,
    token: Option<String>,
    expires_at: Option<String>,
}

#[derive(Debug, Serialize)]
struct AuthStatusResponse {
    auth_required: bool,
    authenticated: bool,
}

async fn auth_login(
    State(state): State<RouterState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(payload): Json<AuthLoginRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let Some(expected) = state.app.config.api_auth_token.as_deref() else {
        return Ok(Json(AuthLoginResponse {
            auth_required: false,
            token: None,
            expires_at: None,
        }));
    };

    let connect_ip = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip());
    let client_ip = extract_client_ip(&headers, connect_ip);
    let now_instant = Instant::now();

    if let Err(retry_after) = state
        .rate_limiters
        .login_failures
        .check_only(&client_ip, now_instant)
    {
        let retry_secs = retry_after_seconds(retry_after);
        warn!(
            client_ip,
            retry_after_secs = retry_secs,
            "blocked login attempt due to brute-force lockout"
        );
        return Err(ApiError::too_many_requests(
            "too many failed login attempts",
            retry_secs,
        ));
    }

    if !verify_webhook_token(expected, &payload.passcode) {
        state
            .rate_limiters
            .login_failures
            .record(&client_ip, now_instant);
        warn!(client_ip, "rejected login with invalid passcode");
        return Err(ApiError::unauthorized("invalid passcode"));
    }

    state.rate_limiters.login_failures.clear(&client_ip);

    let issued = issue_session_token(expected, Utc::now())
        .ok_or_else(|| ApiError::internal("failed to issue session token"))?;

    Ok(Json(AuthLoginResponse {
        auth_required: true,
        token: Some(issued.token),
        expires_at: Some(issued.expires_at.to_rfc3339()),
    }))
}

async fn auth_status(
    State(state): State<RouterState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<impl IntoResponse, ApiError> {
    let Some(expected) = state.app.config.api_auth_token.as_deref() else {
        return Ok(Json(AuthStatusResponse {
            auth_required: false,
            authenticated: true,
        }));
    };

    let Some(provided) = extract_bearer_token(&headers) else {
        return Ok(Json(AuthStatusResponse {
            auth_required: true,
            authenticated: false,
        }));
    };

    let connect_ip = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip());
    let client_ip = extract_client_ip(&headers, connect_ip);
    let now_instant = Instant::now();

    if let Err(retry_after) = state
        .rate_limiters
        .login_failures
        .check_only(&client_ip, now_instant)
    {
        let retry_secs = retry_after_seconds(retry_after);
        warn!(
            client_ip,
            retry_after_secs = retry_secs,
            "blocked auth status check due to brute-force lockout"
        );
        return Err(ApiError::too_many_requests(
            "too many failed authentication attempts",
            retry_secs,
        ));
    }

    let authenticated = verify_bearer_credentials(expected, provided, Utc::now().timestamp());
    if !authenticated {
        state
            .rate_limiters
            .login_failures
            .record(&client_ip, now_instant);
    }

    Ok(Json(AuthStatusResponse {
        auth_required: true,
        authenticated,
    }))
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
        .expose_headers([
            CONTENT_TYPE,
            RETRY_AFTER,
            HeaderName::from_static(DUPLICATE_HEADER),
        ])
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

async fn notify_duplicate_dm(
    state: &AppState,
    recipient_id: &str,
    existing: &Recipe,
    deadline: Instant,
) {
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        warn!(
            recipe_id = %existing.id,
            recipient_id,
            "duplicate DM reply budget exhausted for webhook batch; skipping DM"
        );
        return;
    };
    let base = state.config.app_base_url.trim_end_matches('/');
    let recipe_url = format!("{base}/#/recipes/{}", existing.id);
    match tokio::time::timeout(
        remaining,
        state
            .messenger
            .send_duplicate_recipe_reply(recipient_id, &existing.title, &recipe_url),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            warn!(
                recipe_id = %existing.id,
                recipient_id,
                error = %err,
                "failed to send Instagram duplicate recipe DM reply"
            );
        }
        Err(_) => {
            warn!(
                recipe_id = %existing.id,
                recipient_id,
                "timed out sending Instagram duplicate recipe DM reply"
            );
        }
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
    let mut skipped_duplicates: usize = 0;
    let dm_batch_deadline = Instant::now() + Duration::from_secs(DUPLICATE_REPLY_TIMEOUT_SECS);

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

                let dedup_keys = build_webhook_dedup_keys(
                    msg.source_content_id.as_deref(),
                    msg.source_url.as_deref(),
                    msg.caption.as_deref(),
                    msg.source_author.as_deref(),
                );

                if let Some(existing) = state
                    .repo
                    .find_active_duplicate(&owner_id, &dedup_keys)
                    .await?
                {
                    if source_mid.is_some()
                        && existing.source_message_id.as_deref() == source_mid.as_deref()
                    {
                        info!(
                            owner_id,
                            mid = source_mid.as_deref().unwrap_or(""),
                            existing_recipe_id = %existing.id,
                            "skipping duplicate Instagram webhook message"
                        );
                        continue;
                    }
                    info!(
                        owner_id,
                        existing_recipe_id = %existing.id,
                        mid = source_mid.as_deref().unwrap_or(""),
                        "skipping duplicate Instagram recipe submission"
                    );
                    notify_duplicate_dm(&state, &msg.sender_id, &existing, dm_batch_deadline).await;
                    skipped_duplicates += 1;
                    continue;
                }

                let placeholder_title = derive_placeholder_title(msg.caption.as_deref());
                let mut created_opt = None;
                let mut skip_event = false;
                for attempt in 0..2 {
                    let recipe = Recipe::new_processing(
                        owner_id.clone(),
                        placeholder_title.clone(),
                        msg.source_url.clone(),
                        msg.source_author.clone(),
                    )
                    .with_source_message_id(source_mid.clone())
                    .with_dedup_keys(dedup_keys.clone());

                    match state.repo.create(recipe).await {
                        Ok(created) => {
                            created_opt = Some(created);
                            break;
                        }
                        Err(RepoError::DuplicateSourceMessage(mid)) => {
                            info!(
                                owner_id,
                                mid,
                                "skipping concurrently-inserted duplicate Instagram webhook message"
                            );
                            skip_event = true;
                            break;
                        }
                        Err(RepoError::DuplicateRecipe) => {
                            // PostgreSQL does not guarantee which unique index triggers 23505 first
                            // when a concurrent same-mid redelivery collides with both mid and dedup
                            // indexes. Always check mid first so redeliveries stay silent.
                            if let Some(ref mid) = source_mid {
                                if state
                                    .repo
                                    .find_by_source_message_id(&owner_id, mid)
                                    .await?
                                    .is_some()
                                {
                                    info!(
                                        owner_id,
                                        mid,
                                        "skipping concurrently-inserted duplicate Instagram webhook message"
                                    );
                                    skip_event = true;
                                    break;
                                }
                            }
                            if let Some(existing) = state
                                .repo
                                .find_active_duplicate(&owner_id, &dedup_keys)
                                .await?
                            {
                                if source_mid.is_some()
                                    && existing.source_message_id.as_deref()
                                        == source_mid.as_deref()
                                {
                                    info!(
                                        owner_id,
                                        mid = source_mid.as_deref().unwrap_or(""),
                                        "skipping concurrently-inserted duplicate Instagram webhook message"
                                    );
                                    skip_event = true;
                                    break;
                                }
                                info!(
                                    owner_id,
                                    mid = source_mid.as_deref().unwrap_or(""),
                                    existing_recipe_id = %existing.id,
                                    "skipping concurrently-inserted duplicate Instagram recipe submission"
                                );
                                notify_duplicate_dm(
                                    &state,
                                    &msg.sender_id,
                                    &existing,
                                    dm_batch_deadline,
                                )
                                .await;
                                skipped_duplicates += 1;
                                skip_event = true;
                                break;
                            }
                            if attempt == 1 {
                                warn!(
                                    owner_id,
                                    mid = source_mid.as_deref().unwrap_or(""),
                                    "duplicate recipe conflict remained unresolved after retry"
                                );
                                skip_event = true;
                                break;
                            }
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
                if skip_event {
                    continue;
                }
                let Some(created) = created_opt else {
                    continue;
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
                        .mark_failed(
                            &owner_id,
                            created.id,
                            "レシピ解析ジョブの開始に失敗しました。しばらくしてから再度お試しください。"
                                .to_string(),
                        )
                        .await;
                } else {
                    queued += 1;
                }
            }
        }
    }

    let body = if skipped_duplicates > 0 {
        json!({
            "status": "accepted",
            "queued": queued,
            "skipped_duplicates": skipped_duplicates
        })
    } else {
        json!({
            "status": "accepted",
            "queued": queued
        })
    };

    Ok((StatusCode::OK, Json(body)))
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

fn duplicate_recipe_response(existing: Recipe) -> Response {
    let mut resp = (StatusCode::OK, Json(existing)).into_response();
    resp.headers_mut().insert(
        HeaderName::from_static(DUPLICATE_HEADER),
        HeaderValue::from_static("true"),
    );
    resp
}

async fn ingest_recipe(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<IngestRecipeRequest>,
) -> Result<Response, ApiError> {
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
    let dedup_keys = build_manual_ingest_dedup_keys(
        source_url.as_deref(),
        caption.as_deref(),
        source_author.as_deref(),
        inline_media.as_ref().map(|m| m.bytes.as_slice()),
    );

    if let Some(existing) = state
        .repo
        .find_active_duplicate(&owner_id, &dedup_keys)
        .await?
    {
        info!(
            owner_id,
            existing_recipe_id = %existing.id,
            "returning existing recipe for duplicate manual ingest"
        );
        return Ok(duplicate_recipe_response(existing));
    }

    let placeholder_title = derive_placeholder_title(caption.as_deref());
    let mut created = None;
    for attempt in 0..2 {
        let recipe = Recipe::new_processing(
            owner_id.clone(),
            placeholder_title.clone(),
            source_url.clone(),
            source_author.clone(),
        )
        .with_dedup_keys(dedup_keys.clone())
        .with_cover_image(cover_image.clone());

        match state.repo.create(recipe).await {
            Ok(rec) => {
                created = Some(rec);
                break;
            }
            Err(RepoError::DuplicateRecipe) => {
                if let Some(existing) = state
                    .repo
                    .find_active_duplicate(&owner_id, &dedup_keys)
                    .await?
                {
                    info!(
                        owner_id,
                        existing_recipe_id = %existing.id,
                        "returning concurrently-inserted duplicate recipe for manual ingest"
                    );
                    return Ok(duplicate_recipe_response(existing));
                }
                if attempt == 1 {
                    return Err(ApiError::conflict(
                        "duplicate recipe submission conflicted; please retry",
                    ));
                }
            }
            Err(err) => return Err(err.into()),
        }
    }
    let created = created.ok_or_else(|| ApiError::internal("failed to create recipe"))?;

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
            .mark_failed(
                &owner_id,
                created.id,
                "レシピ解析ジョブの開始に失敗しました。しばらくしてから再度お試しください。"
                    .to_string(),
            )
            .await;
        return Err(ApiError::internal("failed to queue recipe extraction job"));
    }

    Ok((StatusCode::ACCEPTED, Json(created)).into_response())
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
