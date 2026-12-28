use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use thiserror::Error;
use tokio::sync::{Notify, Semaphore};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::domain::{validate_cover_image, ExtractedRecipe, RecipeStatus};
use crate::gemini::{
    AiError, MediaEnrichmentRequest, MediaFetcher, RecipeAiClient, TemporaryMedia,
    TextExtractionRequest,
};
use crate::instagram::{is_instagram_https_permalink, InstagramMessenger};
use crate::repository::RecipeRepository;
use crate::thumbnail::{
    encode_safe_image_data_url, NoopOgImageFetcher, OgImageFetcher, ThumbnailExtractor,
};

#[derive(Debug, Error)]
pub enum DispatchError {
    #[error("failed to enqueue pipeline job: {0}")]
    QueueUnavailable(String),
}

#[derive(Debug, Clone)]
pub struct PipelineJob {
    pub recipe_id: Uuid,
    pub owner_id: String,
    pub caption: Option<String>,
    pub source_url: Option<String>,
    pub source_author: Option<String>,
    pub media_url: Option<String>,
    pub inline_media: Option<TemporaryMedia>,
    pub reply_to_instagram_sender: Option<String>,
}

/// Clean boundary for dispatching asynchronous extraction jobs (swap to AWS SQS in production).
#[async_trait]
pub trait JobDispatcher: Send + Sync {
    async fn dispatch(&self, job: PipelineJob) -> Result<(), DispatchError>;
}

struct Stage2Output {
    extracted: ExtractedRecipe,
    cover_image: Option<String>,
}

/// Two-stage Gemini extraction pipeline:
/// Stage 1 extracts a fast draft from text/caption (`processing` -> `enriching` or `ready`).
/// Stage 2 fetches temporary media in memory only, enriches via multimodal Gemini, extracts a
/// best-effort single-frame JPEG cover thumbnail, and drops raw media bytes immediately.
/// When no Stage 2 thumbnail is obtained and `source_url` is an Instagram permalink, falls back
/// best-effort to fetching the post's `og:image` cover photo.
pub struct RecipePipeline {
    repo: Arc<dyn RecipeRepository>,
    ai: Arc<dyn RecipeAiClient>,
    media_fetcher: Arc<dyn MediaFetcher>,
    thumbnail_extractor: Arc<dyn ThumbnailExtractor>,
    og_image_fetcher: Arc<dyn OgImageFetcher>,
    messenger: Arc<dyn InstagramMessenger>,
    app_base_url: String,
}

impl RecipePipeline {
    pub fn new(
        repo: Arc<dyn RecipeRepository>,
        ai: Arc<dyn RecipeAiClient>,
        media_fetcher: Arc<dyn MediaFetcher>,
        thumbnail_extractor: Arc<dyn ThumbnailExtractor>,
        messenger: Arc<dyn InstagramMessenger>,
        app_base_url: String,
    ) -> Self {
        Self {
            repo,
            ai,
            media_fetcher,
            thumbnail_extractor,
            og_image_fetcher: Arc::new(NoopOgImageFetcher),
            messenger,
            app_base_url: app_base_url.trim_end_matches('/').to_string(),
        }
    }

    pub fn with_og_image_fetcher(mut self, og_image_fetcher: Arc<dyn OgImageFetcher>) -> Self {
        self.og_image_fetcher = og_image_fetcher;
        self
    }

    pub async fn execute(&self, mut job: PipelineJob) {
        let caption = trim_opt(job.caption.take());
        let source_url = trim_opt(job.source_url.take());
        let source_author = trim_opt(job.source_author.take());
        let media_url = trim_opt(job.media_url.take());
        let inline_media = job.inline_media.take();

        let has_text = caption.is_some() || source_url.is_some();
        let has_media = inline_media.is_some() || media_url.is_some();

        if !has_text && !has_media {
            self.fail_recipe(
                &job.owner_id,
                job.recipe_id,
                "レシピの元データ（テキストまたはメディア）がありません".to_string(),
            )
            .await;
            return;
        }

        let mut stage1_draft: Option<ExtractedRecipe> = None;
        let mut stage1_err: Option<String> = None;

        // Stage 1: fast text-only extraction.
        if has_text {
            let text_req = TextExtractionRequest {
                caption: caption.clone(),
                source_url: source_url.clone(),
                source_author: source_author.clone(),
            };

            match self.ai.extract_from_text(&text_req).await {
                Ok(extracted) => {
                    let next_status = if has_media {
                        RecipeStatus::Enriching
                    } else {
                        RecipeStatus::Ready
                    };
                    let stage1_cover = if has_media {
                        None
                    } else {
                        self.resolve_og_cover_image(job.recipe_id, source_url.as_deref())
                            .await
                    };
                    match self
                        .repo
                        .update_extraction(
                            &job.owner_id,
                            job.recipe_id,
                            extracted.clone(),
                            stage1_cover,
                            next_status,
                        )
                        .await
                    {
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            info!(
                                recipe_id = %job.recipe_id,
                                "recipe deleted during Stage 1 processing; aborting pipeline"
                            );
                            return;
                        }
                        Err(e) => {
                            error!(
                                recipe_id = %job.recipe_id,
                                error = %e,
                                "failed to persist Stage 1 recipe extraction"
                            );
                            return;
                        }
                    }
                    info!(
                        recipe_id = %job.recipe_id,
                        status = %next_status,
                        "Stage 1 recipe extraction completed"
                    );
                    stage1_draft = Some(extracted);
                }
                Err(err) => {
                    warn!(
                        recipe_id = %job.recipe_id,
                        error = %err,
                        has_media,
                        "Stage 1 text extraction failed"
                    );
                    if !has_media {
                        self.fail_recipe(
                            &job.owner_id,
                            job.recipe_id,
                            err.user_facing_message().to_string(),
                        )
                        .await;
                        return;
                    }
                    stage1_err = Some(err.to_string());
                }
            }
        }

        let mut final_title = stage1_draft.as_ref().map(|d| d.title.clone());

        // Stage 2: ephemeral multimodal enrichment (media bytes exist strictly inside this block).
        if has_media {
            if stage1_draft.is_none() {
                match self
                    .repo
                    .mark_status(&job.owner_id, job.recipe_id, RecipeStatus::Enriching)
                    .await
                {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        info!(
                            recipe_id = %job.recipe_id,
                            "recipe deleted before Stage 2 enrichment; aborting pipeline"
                        );
                        return;
                    }
                    Err(e) => {
                        error!(
                            recipe_id = %job.recipe_id,
                            error = %e,
                            "failed to update status to enriching"
                        );
                        return;
                    }
                }
            }

            let stage2_result = self
                .run_stage2_ephemeral(
                    inline_media,
                    media_url.as_deref(),
                    caption,
                    source_url.clone(),
                    source_author,
                    stage1_draft.clone(),
                )
                .await;

            match stage2_result {
                Ok(stage2) => {
                    let title = stage2.extracted.title.clone();
                    let mut safe_cover =
                        stage2
                            .cover_image
                            .and_then(|raw| match validate_cover_image(&raw) {
                                Ok(valid) => Some(valid),
                                Err(err) => {
                                    warn!(
                                        recipe_id = %job.recipe_id,
                                        error = %err,
                                        "discarding invalid auto-extracted cover thumbnail before persistence"
                                    );
                                    None
                                }
                            });
                    if safe_cover.is_none() {
                        safe_cover = self
                            .resolve_og_cover_image(job.recipe_id, source_url.as_deref())
                            .await;
                    }
                    match self
                        .repo
                        .update_extraction(
                            &job.owner_id,
                            job.recipe_id,
                            stage2.extracted,
                            safe_cover,
                            RecipeStatus::Ready,
                        )
                        .await
                    {
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            info!(
                                recipe_id = %job.recipe_id,
                                "recipe deleted during Stage 2 enrichment; skipping DM reply"
                            );
                            return;
                        }
                        Err(e) => {
                            error!(
                                recipe_id = %job.recipe_id,
                                error = %e,
                                "failed to persist Stage 2 recipe enrichment"
                            );
                            return;
                        }
                    }
                    info!(
                        recipe_id = %job.recipe_id,
                        "Stage 2 multimodal enrichment completed"
                    );
                    final_title = Some(title);
                }
                Err(err) => {
                    if let Some(draft) = stage1_draft {
                        warn!(
                            recipe_id = %job.recipe_id,
                            error = %err,
                            "Stage 2 enrichment failed; preserving Stage 1 draft as ready"
                        );
                        let og_cover = self
                            .resolve_og_cover_image(job.recipe_id, source_url.as_deref())
                            .await;
                        let persist_result = if og_cover.is_some() {
                            self.repo
                                .update_extraction(
                                    &job.owner_id,
                                    job.recipe_id,
                                    draft.clone(),
                                    og_cover,
                                    RecipeStatus::Ready,
                                )
                                .await
                        } else {
                            self.repo
                                .mark_status(&job.owner_id, job.recipe_id, RecipeStatus::Ready)
                                .await
                        };
                        match persist_result {
                            Ok(Some(_)) => {}
                            Ok(None) => {
                                info!(
                                    recipe_id = %job.recipe_id,
                                    "recipe deleted before Stage 1 fallback ready transition; skipping DM reply"
                                );
                                return;
                            }
                            Err(repo_err) => {
                                error!(
                                    recipe_id = %job.recipe_id,
                                    error = %repo_err,
                                    "failed to mark Stage 1 fallback recipe ready"
                                );
                                return;
                            }
                        }
                        final_title = Some(draft.title);
                    } else {
                        error!(
                            recipe_id = %job.recipe_id,
                            stage1_error = stage1_err.as_deref().unwrap_or(""),
                            stage2_error = %err,
                            "recipe extraction pipeline failed"
                        );
                        self.fail_recipe(
                            &job.owner_id,
                            job.recipe_id,
                            err.user_facing_message().to_string(),
                        )
                        .await;
                        return;
                    }
                }
            }
        }

        if let (Some(recipient_id), Some(title)) = (
            job.reply_to_instagram_sender.as_deref(),
            final_title.as_deref(),
        ) {
            let recipe_url = format!("{}/#/recipes/{}", self.app_base_url, job.recipe_id);
            if let Err(err) = self
                .messenger
                .send_recipe_reply(recipient_id, title, &recipe_url)
                .await
            {
                warn!(
                    recipe_id = %job.recipe_id,
                    recipient_id,
                    error = %err,
                    "failed to send Instagram recipe completion reply"
                );
            }
        }
    }

    /// Runs Stage 2 inside an isolated scope so temporary media bytes are immediately dropped
    /// as soon as Gemini enrichment and best-effort thumbnail extraction complete, and raw media
    /// is never persisted on disk or in DB.
    async fn run_stage2_ephemeral(
        &self,
        inline_media: Option<TemporaryMedia>,
        media_url: Option<&str>,
        caption: Option<String>,
        source_url: Option<String>,
        source_author: Option<String>,
        stage1_draft: Option<ExtractedRecipe>,
    ) -> Result<Stage2Output, AiError> {
        let media = match inline_media {
            Some(m) => m,
            None => {
                let url = media_url.ok_or_else(|| {
                    AiError::MediaFetch("missing media source for Stage 2".to_string())
                })?;
                self.media_fetcher.fetch_temporary(url).await?
            }
        };

        let request = MediaEnrichmentRequest {
            caption,
            source_url,
            source_author,
            stage1_draft,
            media,
        };

        let result = match self.ai.enrich_with_media(&request).await {
            Ok(extracted) => {
                let cover_image = self
                    .thumbnail_extractor
                    .extract_cover_image(&request.media, extracted.cover_timestamp_seconds)
                    .await;
                Ok(Stage2Output {
                    extracted,
                    cover_image,
                })
            }
            Err(err) => Err(err),
        };
        drop(request);
        result
    }

    async fn resolve_og_cover_image(
        &self,
        recipe_id: Uuid,
        source_url: Option<&str>,
    ) -> Option<String> {
        let url = source_url?;
        if !is_instagram_https_permalink(url) {
            return None;
        }

        let media = match self.og_image_fetcher.fetch_og_image(url).await {
            Ok(Some(media)) => media,
            Ok(None) => return None,
            Err(err) => {
                warn!(
                    recipe_id = %recipe_id,
                    error = %err,
                    "best-effort Instagram og:image fetch failed"
                );
                return None;
            }
        };

        if let Some(raw_cover) = self
            .thumbnail_extractor
            .extract_cover_image(&media, None)
            .await
        {
            match validate_cover_image(&raw_cover) {
                Ok(valid) => return Some(valid),
                Err(err) => {
                    warn!(
                        recipe_id = %recipe_id,
                        error = %err,
                        "discarding invalid og:image thumbnail from extractor"
                    );
                }
            }
        }

        match encode_safe_image_data_url(&media.bytes) {
            Some(valid) => Some(valid),
            None => {
                warn!(
                    recipe_id = %recipe_id,
                    byte_len = media.bytes.len(),
                    mime_type = %media.mime_type,
                    "og:image fallback encoding failed validation or exceeded size limit"
                );
                None
            }
        }
    }

    async fn fail_recipe(&self, owner_id: &str, recipe_id: Uuid, error_message: String) {
        if let Err(e) = self
            .repo
            .mark_failed(owner_id, recipe_id, error_message)
            .await
        {
            error!(
                recipe_id = %recipe_id,
                error = %e,
                "failed to mark recipe as failed"
            );
        }
    }
}

struct InFlightGuard {
    in_flight: Arc<AtomicUsize>,
    drained: Arc<Notify>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.in_flight.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.drained.notify_waiters();
        }
    }
}

/// Tokio-backed bounded concurrency dispatcher for single-instance Cloud Run / ECS deployments.
#[derive(Clone)]
pub struct InProcessDispatcher {
    pipeline: Arc<RecipePipeline>,
    semaphore: Arc<Semaphore>,
    in_flight: Arc<AtomicUsize>,
    drained: Arc<Notify>,
}

impl InProcessDispatcher {
    pub fn new(pipeline: Arc<RecipePipeline>, max_concurrency: usize) -> Self {
        let permits = max_concurrency.max(1);
        Self {
            pipeline,
            semaphore: Arc::new(Semaphore::new(permits)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            drained: Arc::new(Notify::new()),
        }
    }

    /// Waits up to `timeout` for all dispatched in-flight pipeline jobs to finish.
    /// Returns the number of jobs still remaining after the timeout expires (0 if fully drained).
    pub async fn drain(&self, timeout: Duration) -> usize {
        let wait = async {
            loop {
                let notified = self.drained.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.in_flight.load(Ordering::SeqCst) == 0 {
                    return;
                }
                notified.await;
            }
        };

        let _ = tokio::time::timeout(timeout, wait).await;
        self.in_flight.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl JobDispatcher for InProcessDispatcher {
    async fn dispatch(&self, job: PipelineJob) -> Result<(), DispatchError> {
        let pipeline = Arc::clone(&self.pipeline);
        let semaphore = Arc::clone(&self.semaphore);
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let guard = InFlightGuard {
            in_flight: Arc::clone(&self.in_flight),
            drained: Arc::clone(&self.drained),
        };

        tokio::spawn(async move {
            let _guard = guard;
            let Ok(_permit) = semaphore.acquire_owned().await else {
                warn!(
                    recipe_id = %job.recipe_id,
                    "pipeline semaphore closed before executing job"
                );
                return;
            };
            pipeline.execute(job).await;
        });

        Ok(())
    }
}

fn trim_opt(val: Option<String>) -> Option<String> {
    val.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}
