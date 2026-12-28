use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use tokio::net::TcpListener;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use magician_backend::api::{build_router, AppState};
use magician_backend::config::AppConfig;
use magician_backend::gemini::{GeminiClient, HttpMediaFetcher};
use magician_backend::instagram::{
    InstagramMessenger, MetaInstagramMessenger, NoopInstagramMessenger,
};
use magician_backend::pipeline::{InProcessDispatcher, RecipePipeline};
use magician_backend::repository::{
    InMemoryRecipeRepository, PgRecipeRepository, RecipeRepository,
};
use magician_backend::thumbnail::{
    EmbedVideoResolver, FfmpegThumbnailExtractor, HttpEmbedVideoResolver, HttpOgImageFetcher,
    NoopOgImageFetcher, NoopThumbnailExtractor, OgImageFetcher, ThumbnailExtractor,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    init_tracing();

    let config = Arc::new(AppConfig::from_env());

    let repo: Arc<dyn RecipeRepository> = match config.database_url.as_deref() {
        Some(url) if !url.eq_ignore_ascii_case("memory") => {
            info!("connecting to PostgreSQL database");
            let pool = PgPoolOptions::new()
                .max_connections(10)
                .acquire_timeout(Duration::from_secs(10))
                .connect(url)
                .await?;
            let pg_repo = PgRecipeRepository::new(pool);
            pg_repo.run_migrations().await?;
            info!("PostgreSQL migrations applied successfully");
            Arc::new(pg_repo)
        }
        _ => {
            warn!(
                "DATABASE_URL is not configured (or set to 'memory'); using ephemeral in-memory repository"
            );
            Arc::new(InMemoryRecipeRepository::new())
        }
    };

    let api_http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(10))
        .build()?;

    let ai = Arc::new(GeminiClient::new(
        api_http.clone(),
        config.gemini_api_key.clone(),
        config.gemini_model.clone(),
        config.gemini_media_model.clone(),
        config.gemini_api_base.clone(),
    ));

    let media_fetcher = Arc::new(HttpMediaFetcher::new(config.media_max_bytes)?);
    let embed_video_resolver: Arc<dyn EmbedVideoResolver> = Arc::new(HttpEmbedVideoResolver::new());

    let (thumbnail_extractor, og_image_fetcher): (
        Arc<dyn ThumbnailExtractor>,
        Arc<dyn OgImageFetcher>,
    ) = if config.auto_cover_thumbnail {
        (
            Arc::new(FfmpegThumbnailExtractor::default()),
            Arc::new(HttpOgImageFetcher::new(config.media_max_bytes)),
        )
    } else {
        info!("AUTO_COVER_THUMBNAIL is disabled; skipping automatic cover thumbnail extraction");
        (
            Arc::new(NoopThumbnailExtractor),
            Arc::new(NoopOgImageFetcher),
        )
    };

    let messenger: Arc<dyn InstagramMessenger> = match config.instagram_access_token.clone() {
        Some(token) => Arc::new(MetaInstagramMessenger::new(
            api_http,
            token,
            config.instagram_graph_api_base.clone(),
        )),
        None => Arc::new(NoopInstagramMessenger),
    };

    let pipeline = Arc::new(
        RecipePipeline::new(
            Arc::clone(&repo),
            ai,
            media_fetcher,
            thumbnail_extractor,
            Arc::clone(&messenger),
            config.app_base_url.clone(),
        )
        .with_embed_video_resolver(embed_video_resolver)
        .with_og_image_fetcher(og_image_fetcher),
    );

    let dispatcher = Arc::new(InProcessDispatcher::new(
        pipeline,
        config.pipeline_concurrency,
    ));

    let state = AppState {
        repo,
        dispatcher: Arc::clone(&dispatcher) as Arc<dyn magician_backend::pipeline::JobDispatcher>,
        messenger,
        config: Arc::clone(&config),
    };

    let app = build_router(state);
    let addr = SocketAddr::from(([0, 0, 0, 0], config.port));
    let listener = TcpListener::bind(addr).await?;
    info!(%addr, "magician-backend listening");

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;

    let remaining = dispatcher.drain(Duration::from_secs(20)).await;
    if remaining > 0 {
        warn!(
            remaining,
            "graceful shutdown drain timed out with in-flight pipeline jobs remaining"
        );
    } else {
        info!("all in-flight pipeline jobs drained cleanly");
    }

    Ok(())
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("magician_backend=info,tower_http=info"));

    let use_json = std::env::var("LOG_FORMAT")
        .map(|v| v.eq_ignore_ascii_case("json"))
        .unwrap_or(false);

    if use_json {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .json()
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    info!("shutdown signal received; draining HTTP server");
}
