use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use thiserror::Error;
use tokio::sync::{Notify, Semaphore};
use tracing::{debug, error, info, info_span, warn, Instrument};
use uuid::Uuid;

use crate::domain::{validate_cover_image, ExtractedRecipe, RecipeStatus};
use crate::gemini::{
    AiError, MediaEnrichmentRequest, MediaFetcher, RecipeAiClient, TemporaryMedia,
    TextExtractionRequest,
};
use crate::instagram::{
    build_instagram_embed_url, is_instagram_https_permalink, InstagramMessenger,
};
use crate::repository::RecipeRepository;
use crate::thumbnail::{
    encode_safe_image_data_url, parse_allowed_embed_poster_url, parse_allowed_embed_video_url,
    EmbedVideoResolver, NoopEmbedVideoResolver, NoopOgImageFetcher, OgImageFetcher,
    ResolvedEmbedMedia, ThumbnailExtractor,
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
/// When no direct media is attached and `source_url` is an Instagram permalink, resolves the
/// public embed page's MP4 `video_url` and play-button-free `poster_url` best-effort in a single
/// fetch before running Stage 2.
/// Stage 2 fetches temporary media in memory only, enriches via multimodal Gemini, extracts a
/// best-effort single-frame JPEG cover thumbnail, and drops raw media bytes immediately.
/// Whenever embed resolution or Stage 2 thumbnail extraction cannot yield a cover photo, prefers
/// the play-button-free embed poster (`EmbeddedMediaImage` / `display_url`) before falling back
/// best-effort to the post's `og:image` while preserving Stage 1 drafts.
pub struct RecipePipeline {
    repo: Arc<dyn RecipeRepository>,
    ai: Arc<dyn RecipeAiClient>,
    media_fetcher: Arc<dyn MediaFetcher>,
    thumbnail_extractor: Arc<dyn ThumbnailExtractor>,
    embed_video_resolver: Arc<dyn EmbedVideoResolver>,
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
            embed_video_resolver: Arc::new(NoopEmbedVideoResolver),
            og_image_fetcher: Arc::new(NoopOgImageFetcher),
            messenger,
            app_base_url: app_base_url.trim_end_matches('/').to_string(),
        }
    }

    pub fn with_embed_video_resolver(
        mut self,
        embed_video_resolver: Arc<dyn EmbedVideoResolver>,
    ) -> Self {
        self.embed_video_resolver = embed_video_resolver;
        self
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
        let has_direct_media = inline_media.is_some() || media_url.is_some();
        let can_resolve_embed_video = !has_direct_media
            && self.embed_video_resolver.is_enabled()
            && source_url
                .as_deref()
                .and_then(build_instagram_embed_url)
                .is_some();
        let may_run_stage2 = has_direct_media || can_resolve_embed_video;

        if !has_text && !has_direct_media {
            self.fail_recipe(
                &job.owner_id,
                job.recipe_id,
                "レシピの元データ（テキストまたはメディア）がありません".to_string(),
            )
            .await;
            return;
        }

        let mut stage1_draft: Option<ExtractedRecipe> = None;
        let mut stage1_err: Option<(String, &'static str)> = None;

        // Stage 1: fast text-only extraction.
        if has_text {
            let text_req = TextExtractionRequest {
                caption: caption.clone(),
                source_url: source_url.clone(),
                source_author: source_author.clone(),
            };

            match self.ai.extract_from_text(&text_req).await {
                Ok(extracted) => {
                    let next_status = if may_run_stage2 {
                        RecipeStatus::Enriching
                    } else {
                        RecipeStatus::Ready
                    };
                    let stage1_cover = if may_run_stage2 {
                        None
                    } else {
                        self.resolve_fallback_cover_image(
                            job.recipe_id,
                            source_url.as_deref(),
                            None,
                            false,
                        )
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
                        may_run_stage2,
                        "Stage 1 text extraction failed"
                    );
                    if !may_run_stage2 {
                        self.fail_recipe(
                            &job.owner_id,
                            job.recipe_id,
                            err.user_facing_message().to_string(),
                        )
                        .await;
                        return;
                    }
                    stage1_err = Some((err.to_string(), err.user_facing_message()));
                }
            }
        }

        let mut final_title = stage1_draft.as_ref().map(|d| d.title.clone());

        // Best-effort Instagram embed resolution (video_url + play-button-free poster_url)
        // in a single HTML fetch when only a permalink was supplied.
        let mut effective_media_url = media_url;
        let mut resolved_from_embed = false;
        let mut embed_poster_url: Option<String> = None;
        let mut embed_already_resolved = false;
        if inline_media.is_none() && effective_media_url.is_none() && can_resolve_embed_video {
            let resolved = self
                .resolve_embed_media(job.recipe_id, source_url.as_deref())
                .await;
            embed_already_resolved = true;
            if let Some(video_url) = resolved.video_url {
                effective_media_url = Some(video_url);
                resolved_from_embed = true;
            }
            embed_poster_url = resolved.poster_url;
        }

        let has_stage2_media = inline_media.is_some() || effective_media_url.is_some();

        // Stage 2: ephemeral multimodal enrichment (media bytes exist strictly inside this block).
        if has_stage2_media {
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
                    effective_media_url.as_deref(),
                    resolved_from_embed,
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
                            .resolve_fallback_cover_image(
                                job.recipe_id,
                                source_url.as_deref(),
                                embed_poster_url.as_deref(),
                                embed_already_resolved,
                            )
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
                        resolved_from_embed,
                        "Stage 2 multimodal enrichment completed"
                    );
                    final_title = Some(title);
                }
                Err(err) => {
                    if let Some(draft) = stage1_draft {
                        warn!(
                            recipe_id = %job.recipe_id,
                            error = %err,
                            resolved_from_embed,
                            "Stage 2 enrichment failed; preserving Stage 1 draft as ready"
                        );
                        if !self
                            .finalize_stage1_fallback_ready(
                                &job.owner_id,
                                job.recipe_id,
                                &draft,
                                source_url.as_deref(),
                                embed_poster_url.as_deref(),
                                embed_already_resolved,
                            )
                            .await
                        {
                            return;
                        }
                        final_title = Some(draft.title);
                    } else {
                        error!(
                            recipe_id = %job.recipe_id,
                            stage1_error = stage1_err.as_ref().map(|(raw, _)| raw.as_str()).unwrap_or(""),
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
        } else if can_resolve_embed_video {
            if let Some(draft) = stage1_draft {
                if !self
                    .finalize_stage1_fallback_ready(
                        &job.owner_id,
                        job.recipe_id,
                        &draft,
                        source_url.as_deref(),
                        embed_poster_url.as_deref(),
                        embed_already_resolved,
                    )
                    .await
                {
                    return;
                }
                final_title = Some(draft.title);
            } else {
                let (raw_err, user_msg) = stage1_err.unwrap_or_else(|| {
                    (
                        "Stage 1 failed and embed video unavailable".to_string(),
                        "AIによるレシピ解析に失敗しました。しばらく時間をおいて再度お試しください。",
                    )
                });
                error!(
                    recipe_id = %job.recipe_id,
                    stage1_error = %raw_err,
                    "recipe extraction pipeline failed after embed video fallback miss"
                );
                self.fail_recipe(&job.owner_id, job.recipe_id, user_msg.to_string())
                    .await;
                return;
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

    async fn finalize_stage1_fallback_ready(
        &self,
        owner_id: &str,
        recipe_id: Uuid,
        draft: &ExtractedRecipe,
        source_url: Option<&str>,
        embed_poster_url: Option<&str>,
        embed_already_resolved: bool,
    ) -> bool {
        let fallback_cover = self
            .resolve_fallback_cover_image(
                recipe_id,
                source_url,
                embed_poster_url,
                embed_already_resolved,
            )
            .await;
        let persist_result = if fallback_cover.is_some() {
            self.repo
                .update_extraction(
                    owner_id,
                    recipe_id,
                    draft.clone(),
                    fallback_cover,
                    RecipeStatus::Ready,
                )
                .await
        } else {
            self.repo
                .mark_status(owner_id, recipe_id, RecipeStatus::Ready)
                .await
        };
        match persist_result {
            Ok(Some(_)) => true,
            Ok(None) => {
                info!(
                    recipe_id = %recipe_id,
                    "recipe deleted before Stage 1 fallback ready transition; skipping DM reply"
                );
                false
            }
            Err(repo_err) => {
                error!(
                    recipe_id = %recipe_id,
                    error = %repo_err,
                    "failed to mark Stage 1 fallback recipe ready"
                );
                false
            }
        }
    }

    async fn resolve_embed_media(
        &self,
        recipe_id: Uuid,
        source_url: Option<&str>,
    ) -> ResolvedEmbedMedia {
        let Some(url) = source_url else {
            return ResolvedEmbedMedia::default();
        };
        if build_instagram_embed_url(url).is_none() {
            return ResolvedEmbedMedia::default();
        }

        let span = info_span!("embed_resolve", recipe_id = %recipe_id);
        match self
            .embed_video_resolver
            .resolve_embed_media(url)
            .instrument(span)
            .await
        {
            Ok(resolved) => {
                let video_url =
                    resolved.video_url.and_then(
                        |raw_video_url| match parse_allowed_embed_video_url(&raw_video_url) {
                            Some(valid) => Some(valid),
                            None => {
                                warn!(
                                    recipe_id = %recipe_id,
                                    "discarding disallowed Instagram embed video_url from resolver"
                                );
                                None
                            }
                        },
                    );
                let poster_url = resolved.poster_url.and_then(|raw_poster_url| {
                    match parse_allowed_embed_poster_url(&raw_poster_url) {
                        Some(valid) => Some(valid),
                        None => {
                            warn!(
                                recipe_id = %recipe_id,
                                "discarding disallowed Instagram embed poster_url from resolver"
                            );
                            None
                        }
                    }
                });
                ResolvedEmbedMedia {
                    video_url,
                    poster_url,
                }
            }
            Err(err) => {
                debug!(
                    recipe_id = %recipe_id,
                    error = %err,
                    "best-effort Instagram embed media resolution failed"
                );
                ResolvedEmbedMedia::default()
            }
        }
    }

    /// Runs Stage 2 inside an isolated scope so temporary media bytes are immediately dropped
    /// as soon as Gemini enrichment and best-effort thumbnail extraction complete, and raw media
    /// is never persisted on disk or in DB.
    #[allow(clippy::too_many_arguments)]
    async fn run_stage2_ephemeral(
        &self,
        inline_media: Option<TemporaryMedia>,
        media_url: Option<&str>,
        expect_video: bool,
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
                if expect_video {
                    let fetched = self.media_fetcher.fetch_embed_video(url).await?;
                    normalize_embed_video_media(fetched)?
                } else {
                    self.media_fetcher.fetch_temporary(url).await?
                }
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

    async fn resolve_fallback_cover_image(
        &self,
        recipe_id: Uuid,
        source_url: Option<&str>,
        pre_resolved_poster_url: Option<&str>,
        embed_already_resolved: bool,
    ) -> Option<String> {
        if !self.og_image_fetcher.is_enabled() {
            return None;
        }
        let url = source_url?;
        if !is_instagram_https_permalink(url) {
            return None;
        }

        // 1. Prefer play-button-free poster image from `/embed/captioned/` (`EmbeddedMediaImage` / `display_url`).
        //    All poster URLs reaching this point have already been validated via `resolve_embed_media`,
        //    and `HttpOgImageFetcher::fetch_embed_poster_image` also re-validates every hop.
        let mut poster_url = pre_resolved_poster_url.map(ToOwned::to_owned);
        if poster_url.is_none()
            && !embed_already_resolved
            && self.embed_video_resolver.is_enabled()
            && build_instagram_embed_url(url).is_some()
        {
            poster_url = self
                .resolve_embed_media(recipe_id, Some(url))
                .await
                .poster_url;
        }

        if let Some(ref valid_poster_url) = poster_url {
            match self
                .og_image_fetcher
                .fetch_embed_poster_image(valid_poster_url)
                .await
            {
                Ok(Some(media)) => {
                    if let Some(cover) = self
                        .encode_cover_image_media(recipe_id, &media, "embed poster")
                        .await
                    {
                        info!(
                            recipe_id = %recipe_id,
                            "populated cover image from Instagram embed poster"
                        );
                        return Some(cover);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    warn!(
                        recipe_id = %recipe_id,
                        error = %err,
                        "best-effort Instagram embed poster fetch failed; falling back to og:image"
                    );
                }
            }
        }

        // 2. Final fallback: conventional `og:image` from the permalink HTML.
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

        let cover = self
            .encode_cover_image_media(recipe_id, &media, "og:image")
            .await;
        if cover.is_some() {
            info!(
                recipe_id = %recipe_id,
                "populated cover image from Instagram og:image fallback"
            );
        }
        cover
    }

    async fn encode_cover_image_media(
        &self,
        recipe_id: Uuid,
        media: &TemporaryMedia,
        source_label: &'static str,
    ) -> Option<String> {
        if let Some(raw_cover) = self
            .thumbnail_extractor
            .extract_cover_image(media, None)
            .await
        {
            match validate_cover_image(&raw_cover) {
                Ok(valid) => return Some(valid),
                Err(err) => {
                    warn!(
                        recipe_id = %recipe_id,
                        source = source_label,
                        error = %err,
                        "discarding invalid fallback thumbnail from extractor"
                    );
                }
            }
        }

        match encode_safe_image_data_url(&media.bytes) {
            Some(valid) => Some(valid),
            None => {
                warn!(
                    recipe_id = %recipe_id,
                    source = source_label,
                    byte_len = media.bytes.len(),
                    mime_type = %media.mime_type,
                    "fallback cover image encoding failed validation or exceeded size limit"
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

fn normalize_embed_video_media(mut media: TemporaryMedia) -> Result<TemporaryMedia, AiError> {
    let base_mime = media
        .mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    match base_mime.as_str() {
        "video/mp4" | "video/quicktime" | "video/webm" | "video/x-m4v" | "video/3gpp"
        | "video/mpeg" | "video/ogg" => {
            media.mime_type = base_mime;
            Ok(media)
        }
        "application/octet-stream" | "" => {
            if media.bytes.len() >= 12 && &media.bytes[4..8] == b"ftyp" {
                media.mime_type = "video/mp4".to_string();
                Ok(media)
            } else if media.bytes.len() >= 4 && media.bytes[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
                media.mime_type = "video/webm".to_string();
                Ok(media)
            } else {
                Err(AiError::MediaFetch(format!(
                    "resolved embed video URL returned unrecognized octet-stream payload (mime={})",
                    media.mime_type
                )))
            }
        }
        _ => Err(AiError::MediaFetch(format!(
            "resolved embed video URL returned non-video MIME type: {}",
            media.mime_type
        ))),
    }
}

fn trim_opt(val: Option<String>) -> Option<String> {
    val.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}
