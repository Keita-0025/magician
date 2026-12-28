use std::collections::HashMap;
use std::str::FromStr;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use sqlx::postgres::PgRow;
use sqlx::types::Json;
use sqlx::{PgPool, Postgres, QueryBuilder, Row};
use thiserror::Error;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::dedup::{normalize_source_url, SourceDedupKeys};
use crate::domain::{
    validate_cover_image, ExtractedRecipe, Ingredient, Recipe, RecipeFilter, RecipePatch,
    RecipeStatus, RecipeStep, ValidationError,
};

#[derive(Debug, Error)]
pub enum RepoError {
    #[error("validation error: {0}")]
    Validation(#[from] ValidationError),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("duplicate source message id: {0}")]
    DuplicateSourceMessage(String),
    #[error("duplicate active recipe")]
    DuplicateRecipe,
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("migration error: {0}")]
    Migration(#[from] sqlx::migrate::MigrateError),
    #[error("corrupted record data: {0}")]
    InvalidData(String),
}

#[async_trait]
pub trait RecipeRepository: Send + Sync {
    async fn create(&self, recipe: Recipe) -> Result<Recipe, RepoError>;
    async fn get(&self, owner_id: &str, id: Uuid) -> Result<Option<Recipe>, RepoError>;
    async fn find_by_source_message_id(
        &self,
        owner_id: &str,
        mid: &str,
    ) -> Result<Option<Uuid>, RepoError>;
    async fn find_active_duplicate(
        &self,
        owner_id: &str,
        keys: &SourceDedupKeys,
    ) -> Result<Option<Recipe>, RepoError>;
    async fn list(&self, owner_id: &str, filter: &RecipeFilter) -> Result<Vec<Recipe>, RepoError>;
    async fn server_time(&self) -> Result<DateTime<Utc>, RepoError> {
        Ok(Utc::now())
    }
    async fn update_extraction(
        &self,
        owner_id: &str,
        id: Uuid,
        extracted: ExtractedRecipe,
        cover_image: Option<String>,
        status: RecipeStatus,
    ) -> Result<Option<Recipe>, RepoError>;
    async fn mark_failed(
        &self,
        owner_id: &str,
        id: Uuid,
        error_message: String,
    ) -> Result<Option<Recipe>, RepoError>;
    async fn mark_status(
        &self,
        owner_id: &str,
        id: Uuid,
        status: RecipeStatus,
    ) -> Result<Option<Recipe>, RepoError>;
    async fn patch(
        &self,
        owner_id: &str,
        id: Uuid,
        patch: RecipePatch,
    ) -> Result<Option<Recipe>, RepoError>;
    async fn delete(&self, owner_id: &str, id: Uuid) -> Result<bool, RepoError>;
}

const SELECT_COLUMNS: &str = "\
    id, owner_id, title, summary, servings, cook_time_minutes, tags, \
    ingredients, steps, source_url, source_author, source_message_id, \
    source_content_id, normalized_source_url, source_fingerprint, \
    cover_image, is_generated_recipe, is_favorite, memo, status, error_message, \
    created_at, updated_at";

fn cook_time_to_i32(cook_time: Option<u32>) -> Result<Option<i32>, RepoError> {
    cook_time
        .map(|v| {
            i32::try_from(v).map_err(|_| RepoError::Validation(ValidationError::InvalidCookTime))
        })
        .transpose()
}

#[derive(Clone)]
pub struct PgRecipeRepository {
    pool: PgPool,
}

impl PgRecipeRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn run_migrations(&self) -> Result<(), RepoError> {
        sqlx::migrate!("../migrations").run(&self.pool).await?;
        Ok(())
    }
}

fn row_to_recipe(row: &PgRow) -> Result<Recipe, RepoError> {
    let status_str: String = row.try_get("status")?;
    let status = RecipeStatus::from_str(&status_str)
        .map_err(|e| RepoError::InvalidData(format!("invalid status '{status_str}': {e}")))?;

    let cook_time_raw: Option<i32> = row.try_get("cook_time_minutes")?;
    let cook_time_minutes = cook_time_raw.and_then(|v| u32::try_from(v).ok());

    let ingredients: Json<Vec<Ingredient>> = row.try_get("ingredients")?;
    let steps: Json<Vec<RecipeStep>> = row.try_get("steps")?;

    Ok(Recipe {
        id: row.try_get("id")?,
        owner_id: row.try_get("owner_id")?,
        title: row.try_get("title")?,
        summary: row.try_get("summary")?,
        servings: row.try_get("servings")?,
        cook_time_minutes,
        tags: row.try_get("tags")?,
        ingredients: ingredients.0,
        steps: steps.0,
        source_url: row.try_get("source_url")?,
        source_author: row.try_get("source_author")?,
        source_message_id: row.try_get("source_message_id")?,
        source_content_id: row.try_get("source_content_id")?,
        normalized_source_url: row.try_get("normalized_source_url")?,
        source_fingerprint: row.try_get("source_fingerprint")?,
        cover_image: row.try_get("cover_image")?,
        is_generated_recipe: row.try_get("is_generated_recipe")?,
        is_favorite: row.try_get("is_favorite")?,
        memo: row.try_get("memo")?,
        status,
        error_message: row.try_get("error_message")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}

fn map_active_dedup_violation(err: &sqlx::Error) -> Option<RepoError> {
    let sqlx::Error::Database(db_err) = err else {
        return None;
    };
    if db_err.code().as_deref() != Some("23505") {
        return None;
    }
    match db_err.constraint() {
        Some(
            "idx_recipes_owner_source_content_id_active"
            | "idx_recipes_owner_normalized_source_url_active"
            | "idx_recipes_owner_source_fingerprint_active",
        ) => Some(RepoError::DuplicateRecipe),
        _ => None,
    }
}

fn map_unique_violation(err: &sqlx::Error, recipe: &Recipe) -> Option<RepoError> {
    let sqlx::Error::Database(db_err) = err else {
        return None;
    };
    if db_err.code().as_deref() != Some("23505") {
        return None;
    }
    if db_err.constraint() == Some("idx_recipes_owner_source_mid") {
        return Some(RepoError::DuplicateSourceMessage(
            recipe.source_message_id.clone().unwrap_or_default(),
        ));
    }
    map_active_dedup_violation(err)
}

#[async_trait]
impl RecipeRepository for PgRecipeRepository {
    async fn create(&self, recipe: Recipe) -> Result<Recipe, RepoError> {
        let cook_time = cook_time_to_i32(recipe.cook_time_minutes)?;
        let cover_image = recipe
            .cover_image
            .as_deref()
            .map(validate_cover_image)
            .transpose()?;
        let sql = format!(
            "INSERT INTO recipes (
                id, owner_id, title, summary, servings, cook_time_minutes, tags,
                ingredients, steps, source_url, source_author, source_message_id,
                source_content_id, normalized_source_url, source_fingerprint,
                cover_image, is_generated_recipe, is_favorite, memo, status, error_message,
                created_at, updated_at
            ) VALUES (
                $1, $2, $3, $4, $5, $6, $7,
                $8, $9, $10, $11, $12,
                $13, $14, $15,
                $16, $17, $18, $19, $20, $21,
                clock_timestamp(), clock_timestamp()
            ) RETURNING {SELECT_COLUMNS}"
        );

        let row = sqlx::query(&sql)
            .bind(recipe.id)
            .bind(&recipe.owner_id)
            .bind(&recipe.title)
            .bind(&recipe.summary)
            .bind(recipe.servings)
            .bind(cook_time)
            .bind(&recipe.tags)
            .bind(Json(&recipe.ingredients))
            .bind(Json(&recipe.steps))
            .bind(&recipe.source_url)
            .bind(&recipe.source_author)
            .bind(&recipe.source_message_id)
            .bind(&recipe.source_content_id)
            .bind(&recipe.normalized_source_url)
            .bind(&recipe.source_fingerprint)
            .bind(&cover_image)
            .bind(recipe.is_generated_recipe)
            .bind(recipe.is_favorite)
            .bind(&recipe.memo)
            .bind(recipe.status.as_str())
            .bind(&recipe.error_message)
            .fetch_one(&self.pool)
            .await
            .map_err(|err| {
                map_unique_violation(&err, &recipe).unwrap_or(RepoError::Database(err))
            })?;

        row_to_recipe(&row)
    }

    async fn get(&self, owner_id: &str, id: Uuid) -> Result<Option<Recipe>, RepoError> {
        let sql = format!("SELECT {SELECT_COLUMNS} FROM recipes WHERE owner_id = $1 AND id = $2");
        let row = sqlx::query(&sql)
            .bind(owner_id)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;

        row.as_ref().map(row_to_recipe).transpose()
    }

    async fn find_by_source_message_id(
        &self,
        owner_id: &str,
        mid: &str,
    ) -> Result<Option<Uuid>, RepoError> {
        let id: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM recipes WHERE owner_id = $1 AND source_message_id = $2",
        )
        .bind(owner_id)
        .bind(mid)
        .fetch_optional(&self.pool)
        .await?;

        Ok(id)
    }

    async fn find_active_duplicate(
        &self,
        owner_id: &str,
        keys: &SourceDedupKeys,
    ) -> Result<Option<Recipe>, RepoError> {
        if keys.is_empty() {
            return Ok(None);
        }

        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(format!(
            "SELECT {SELECT_COLUMNS} FROM recipes WHERE owner_id = "
        ));
        qb.push_bind(owner_id);
        qb.push(" AND status <> 'failed' AND (");

        let mut need_or = false;
        if let Some(ref content_id) = keys.source_content_id {
            qb.push("source_content_id = ");
            qb.push_bind(content_id);
            need_or = true;
        }
        if let Some(ref norm_url) = keys.normalized_source_url {
            if need_or {
                qb.push(" OR ");
            }
            qb.push("normalized_source_url = ");
            qb.push_bind(norm_url);
            need_or = true;
        }
        if let Some(ref fp) = keys.source_fingerprint {
            if need_or {
                qb.push(" OR ");
            }
            qb.push("source_fingerprint = ");
            qb.push_bind(fp);
        }
        qb.push(") ORDER BY updated_at DESC, id DESC LIMIT 1");

        if let Some(row) = qb.build().fetch_optional(&self.pool).await? {
            return row_to_recipe(&row).map(Some);
        }

        // Legacy fallback: scan only lightweight (id, source_url) columns for pre-migration rows
        // where `normalized_source_url` is NULL, then load the full recipe only on a match.
        if let Some(ref target_norm_url) = keys.normalized_source_url {
            let rows = sqlx::query(
                "SELECT id, source_url FROM recipes \
                 WHERE owner_id = $1 \
                   AND status <> 'failed' \
                   AND normalized_source_url IS NULL \
                   AND source_url IS NOT NULL \
                 ORDER BY updated_at DESC, id DESC",
            )
            .bind(owner_id)
            .fetch_all(&self.pool)
            .await?;
            for row in rows {
                let raw_url: Option<String> = row.try_get("source_url")?;
                if raw_url.as_deref().and_then(normalize_source_url).as_deref()
                    == Some(target_norm_url.as_str())
                {
                    let matched_id: Uuid = row.try_get("id")?;
                    if let Some(matched) = self.get(owner_id, matched_id).await? {
                        if matched.status != RecipeStatus::Failed {
                            return Ok(Some(matched));
                        }
                    }
                }
            }
        }

        Ok(None)
    }

    async fn server_time(&self) -> Result<DateTime<Utc>, RepoError> {
        let now: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&self.pool)
            .await?;
        Ok(now)
    }

    async fn list(&self, owner_id: &str, filter: &RecipeFilter) -> Result<Vec<Recipe>, RepoError> {
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(format!(
            "SELECT {SELECT_COLUMNS} FROM recipes WHERE owner_id = "
        ));
        qb.push_bind(owner_id);

        if let Some(fav) = filter.favorite {
            qb.push(" AND is_favorite = ");
            qb.push_bind(fav);
        }

        if let Some(updated_since) = filter.updated_since {
            qb.push(" AND updated_at >= ");
            qb.push_bind(updated_since);
        }

        if let Some(tag) = filter
            .tag
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            qb.push(" AND tags @> ARRAY[");
            qb.push_bind(tag);
            qb.push("]::text[]");
        }

        if let Some(q) = filter.q.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
            let pattern = format!("%{}%", escape_like(q));
            qb.push(" AND (title ILIKE ");
            qb.push_bind(pattern.clone());
            qb.push(" ESCAPE '\\' OR summary ILIKE ");
            qb.push_bind(pattern.clone());
            qb.push(" ESCAPE '\\' OR array_to_string(tags, ' ') ILIKE ");
            qb.push_bind(pattern.clone());
            qb.push(" ESCAPE '\\' OR ingredients::text ILIKE ");
            qb.push_bind(pattern);
            qb.push(" ESCAPE '\\')");
        }

        qb.push(" ORDER BY updated_at DESC, id DESC");

        let rows = qb.build().fetch_all(&self.pool).await?;
        rows.iter().map(row_to_recipe).collect()
    }

    async fn update_extraction(
        &self,
        owner_id: &str,
        id: Uuid,
        extracted: ExtractedRecipe,
        cover_image: Option<String>,
        status: RecipeStatus,
    ) -> Result<Option<Recipe>, RepoError> {
        let cook_time = cook_time_to_i32(extracted.cook_time_minutes)?;
        let validated_cover = cover_image
            .as_deref()
            .map(validate_cover_image)
            .transpose()?;
        let sql = format!(
            "UPDATE recipes
             SET title = $3,
                 summary = $4,
                 servings = $5,
                 cook_time_minutes = $6,
                 tags = $7,
                 ingredients = $8,
                 steps = $9,
                 is_generated_recipe = $10,
                 status = $11,
                 cover_image = COALESCE(cover_image, $12),
                 error_message = NULL,
                 updated_at = clock_timestamp()
             WHERE owner_id = $1 AND id = $2
             RETURNING {SELECT_COLUMNS}"
        );

        let row = sqlx::query(&sql)
            .bind(owner_id)
            .bind(id)
            .bind(&extracted.title)
            .bind(&extracted.summary)
            .bind(extracted.servings)
            .bind(cook_time)
            .bind(&extracted.tags)
            .bind(Json(&extracted.ingredients))
            .bind(Json(&extracted.steps))
            .bind(extracted.is_generated_recipe)
            .bind(status.as_str())
            .bind(&validated_cover)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| map_active_dedup_violation(&err).unwrap_or(RepoError::Database(err)))?;

        row.as_ref().map(row_to_recipe).transpose()
    }

    async fn mark_failed(
        &self,
        owner_id: &str,
        id: Uuid,
        error_message: String,
    ) -> Result<Option<Recipe>, RepoError> {
        let sql = format!(
            "UPDATE recipes
             SET status = 'failed',
                 error_message = $3,
                 updated_at = clock_timestamp()
             WHERE owner_id = $1 AND id = $2
             RETURNING {SELECT_COLUMNS}"
        );

        let row = sqlx::query(&sql)
            .bind(owner_id)
            .bind(id)
            .bind(error_message)
            .fetch_optional(&self.pool)
            .await?;

        row.as_ref().map(row_to_recipe).transpose()
    }

    async fn mark_status(
        &self,
        owner_id: &str,
        id: Uuid,
        status: RecipeStatus,
    ) -> Result<Option<Recipe>, RepoError> {
        let sql = format!(
            "UPDATE recipes
             SET status = $3,
                 updated_at = clock_timestamp()
             WHERE owner_id = $1 AND id = $2
             RETURNING {SELECT_COLUMNS}"
        );

        let row = sqlx::query(&sql)
            .bind(owner_id)
            .bind(id)
            .bind(status.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| map_active_dedup_violation(&err).unwrap_or(RepoError::Database(err)))?;

        row.as_ref().map(row_to_recipe).transpose()
    }

    async fn patch(
        &self,
        owner_id: &str,
        id: Uuid,
        patch: RecipePatch,
    ) -> Result<Option<Recipe>, RepoError> {
        patch.validate()?;

        let mut tx = self.pool.begin().await?;
        let select_sql = format!(
            "SELECT {SELECT_COLUMNS} FROM recipes WHERE owner_id = $1 AND id = $2 FOR UPDATE"
        );
        let existing_row = sqlx::query(&select_sql)
            .bind(owner_id)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;

        let Some(row) = existing_row else {
            tx.rollback().await?;
            return Ok(None);
        };

        let mut recipe = row_to_recipe(&row)?;
        if matches!(
            recipe.status,
            RecipeStatus::Processing | RecipeStatus::Enriching
        ) && patch.touches_extracted_fields()
        {
            tx.rollback().await?;
            return Err(RepoError::Conflict(
                "cannot modify extracted recipe fields while AI extraction is in progress"
                    .to_string(),
            ));
        }
        let now = Utc::now();
        patch.apply_to(&mut recipe, now)?;

        let cook_time = cook_time_to_i32(recipe.cook_time_minutes)?;
        let update_sql = format!(
            "UPDATE recipes
             SET title = $3,
                 summary = $4,
                 servings = $5,
                 cook_time_minutes = $6,
                 tags = $7,
                 ingredients = $8,
                 steps = $9,
                 is_favorite = $10,
                 memo = $11,
                 cover_image = $12,
                 updated_at = clock_timestamp()
             WHERE owner_id = $1 AND id = $2
             RETURNING {SELECT_COLUMNS}"
        );

        let updated_row = sqlx::query(&update_sql)
            .bind(owner_id)
            .bind(id)
            .bind(&recipe.title)
            .bind(&recipe.summary)
            .bind(recipe.servings)
            .bind(cook_time)
            .bind(&recipe.tags)
            .bind(Json(&recipe.ingredients))
            .bind(Json(&recipe.steps))
            .bind(recipe.is_favorite)
            .bind(&recipe.memo)
            .bind(&recipe.cover_image)
            .fetch_one(&mut *tx)
            .await?;

        tx.commit().await?;
        row_to_recipe(&updated_row).map(Some)
    }

    async fn delete(&self, owner_id: &str, id: Uuid) -> Result<bool, RepoError> {
        let result = sqlx::query("DELETE FROM recipes WHERE owner_id = $1 AND id = $2")
            .bind(owner_id)
            .bind(id)
            .execute(&self.pool)
            .await?;

        Ok(result.rows_affected() > 0)
    }
}

/// Fast thread-safe in-memory repository used for unit/API testing and DB-less local runs.
#[derive(Default)]
pub struct InMemoryRecipeRepository {
    records: RwLock<HashMap<Uuid, Recipe>>,
}

impl InMemoryRecipeRepository {
    pub fn new() -> Self {
        Self::default()
    }
}

fn next_updated_at(previous: DateTime<Utc>) -> DateTime<Utc> {
    let now = Utc::now();
    if now > previous {
        now
    } else {
        previous + Duration::microseconds(1)
    }
}

fn matches_query(recipe: &Recipe, q_lower: &str) -> bool {
    if recipe.title.to_lowercase().contains(q_lower) {
        return true;
    }
    if recipe.summary.to_lowercase().contains(q_lower) {
        return true;
    }
    if recipe
        .tags
        .iter()
        .any(|t| t.to_lowercase().contains(q_lower))
    {
        return true;
    }
    recipe.ingredients.iter().any(|ing| {
        ing.name.to_lowercase().contains(q_lower)
            || ing
                .note
                .as_deref()
                .is_some_and(|n| n.to_lowercase().contains(q_lower))
            || ing
                .group
                .as_deref()
                .is_some_and(|g| g.to_lowercase().contains(q_lower))
    })
}

fn has_active_dedup_conflict(
    records: &HashMap<Uuid, Recipe>,
    candidate: &Recipe,
    exclude_id: Option<Uuid>,
) -> bool {
    records.values().any(|existing| {
        if exclude_id == Some(existing.id)
            || existing.owner_id != candidate.owner_id
            || existing.status == RecipeStatus::Failed
        {
            return false;
        }
        let same_content_id = candidate
            .source_content_id
            .as_deref()
            .is_some_and(|cid| existing.source_content_id.as_deref() == Some(cid));
        let same_norm_url = candidate
            .normalized_source_url
            .as_deref()
            .is_some_and(|url| existing.normalized_source_url.as_deref() == Some(url));
        let same_fp = candidate
            .source_fingerprint
            .as_deref()
            .is_some_and(|fp| existing.source_fingerprint.as_deref() == Some(fp));
        same_content_id || same_norm_url || same_fp
    })
}

#[async_trait]
impl RecipeRepository for InMemoryRecipeRepository {
    async fn create(&self, mut recipe: Recipe) -> Result<Recipe, RepoError> {
        cook_time_to_i32(recipe.cook_time_minutes)?;
        recipe.cover_image = recipe
            .cover_image
            .as_deref()
            .map(validate_cover_image)
            .transpose()?;
        let mut guard = self.records.write().await;
        if let Some(ref mid) = recipe.source_message_id {
            if guard.values().any(|existing| {
                existing.owner_id == recipe.owner_id
                    && existing.source_message_id.as_deref() == Some(mid.as_str())
            }) {
                return Err(RepoError::DuplicateSourceMessage(mid.clone()));
            }
        }
        if recipe.status != RecipeStatus::Failed && has_active_dedup_conflict(&guard, &recipe, None)
        {
            return Err(RepoError::DuplicateRecipe);
        }
        guard.insert(recipe.id, recipe.clone());
        Ok(recipe)
    }

    async fn get(&self, owner_id: &str, id: Uuid) -> Result<Option<Recipe>, RepoError> {
        let guard = self.records.read().await;
        Ok(guard.get(&id).filter(|r| r.owner_id == owner_id).cloned())
    }

    async fn find_by_source_message_id(
        &self,
        owner_id: &str,
        mid: &str,
    ) -> Result<Option<Uuid>, RepoError> {
        let guard = self.records.read().await;
        Ok(guard
            .values()
            .find(|r| r.owner_id == owner_id && r.source_message_id.as_deref() == Some(mid))
            .map(|r| r.id))
    }

    async fn find_active_duplicate(
        &self,
        owner_id: &str,
        keys: &SourceDedupKeys,
    ) -> Result<Option<Recipe>, RepoError> {
        if keys.is_empty() {
            return Ok(None);
        }

        let guard = self.records.read().await;
        let mut active: Vec<&Recipe> = guard
            .values()
            .filter(|r| r.owner_id == owner_id && r.status != RecipeStatus::Failed)
            .collect();
        active.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.id.cmp(&a.id))
        });

        if let Some(found) = active.iter().find(|r| {
            keys.source_content_id
                .as_deref()
                .is_some_and(|cid| r.source_content_id.as_deref() == Some(cid))
                || keys
                    .normalized_source_url
                    .as_deref()
                    .is_some_and(|url| r.normalized_source_url.as_deref() == Some(url))
                || keys
                    .source_fingerprint
                    .as_deref()
                    .is_some_and(|fp| r.source_fingerprint.as_deref() == Some(fp))
        }) {
            return Ok(Some((*found).clone()));
        }

        if let Some(ref target_norm_url) = keys.normalized_source_url {
            if let Some(found) = active.iter().find(|r| {
                r.normalized_source_url.is_none()
                    && r.source_url
                        .as_deref()
                        .and_then(normalize_source_url)
                        .as_deref()
                        == Some(target_norm_url.as_str())
            }) {
                return Ok(Some((*found).clone()));
            }
        }

        Ok(None)
    }

    async fn server_time(&self) -> Result<DateTime<Utc>, RepoError> {
        Ok(Utc::now())
    }

    async fn list(&self, owner_id: &str, filter: &RecipeFilter) -> Result<Vec<Recipe>, RepoError> {
        let guard = self.records.read().await;
        let q_lower = filter
            .q
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_lowercase);
        let tag_filter = filter
            .tag
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty());

        let mut results: Vec<Recipe> = guard
            .values()
            .filter(|r| r.owner_id == owner_id)
            .filter(|r| filter.favorite.is_none_or(|fav| r.is_favorite == fav))
            .filter(|r| {
                filter
                    .updated_since
                    .is_none_or(|since| r.updated_at >= since)
            })
            .filter(|r| tag_filter.is_none_or(|tag| r.tags.iter().any(|t| t == tag)))
            .filter(|r| q_lower.as_deref().is_none_or(|q| matches_query(r, q)))
            .cloned()
            .collect();

        results.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(results)
    }

    async fn update_extraction(
        &self,
        owner_id: &str,
        id: Uuid,
        extracted: ExtractedRecipe,
        cover_image: Option<String>,
        status: RecipeStatus,
    ) -> Result<Option<Recipe>, RepoError> {
        cook_time_to_i32(extracted.cook_time_minutes)?;
        let validated_cover = cover_image
            .as_deref()
            .map(validate_cover_image)
            .transpose()?;
        let mut guard = self.records.write().await;
        let Some(current) = guard.get(&id).filter(|r| r.owner_id == owner_id).cloned() else {
            return Ok(None);
        };
        if status != RecipeStatus::Failed && has_active_dedup_conflict(&guard, &current, Some(id)) {
            return Err(RepoError::DuplicateRecipe);
        }
        let recipe = guard.get_mut(&id).expect("checked above");

        recipe.title = extracted.title;
        recipe.summary = extracted.summary;
        recipe.servings = extracted.servings;
        recipe.cook_time_minutes = extracted.cook_time_minutes;
        recipe.tags = extracted.tags;
        recipe.ingredients = extracted.ingredients;
        recipe.steps = extracted.steps;
        recipe.is_generated_recipe = extracted.is_generated_recipe;
        if recipe.cover_image.is_none() {
            recipe.cover_image = validated_cover;
        }
        recipe.status = status;
        recipe.error_message = None;
        recipe.updated_at = next_updated_at(recipe.updated_at);

        Ok(Some(recipe.clone()))
    }

    async fn mark_failed(
        &self,
        owner_id: &str,
        id: Uuid,
        error_message: String,
    ) -> Result<Option<Recipe>, RepoError> {
        let mut guard = self.records.write().await;
        let Some(recipe) = guard.get_mut(&id).filter(|r| r.owner_id == owner_id) else {
            return Ok(None);
        };

        recipe.status = RecipeStatus::Failed;
        recipe.error_message = Some(error_message);
        recipe.updated_at = next_updated_at(recipe.updated_at);

        Ok(Some(recipe.clone()))
    }

    async fn mark_status(
        &self,
        owner_id: &str,
        id: Uuid,
        status: RecipeStatus,
    ) -> Result<Option<Recipe>, RepoError> {
        let mut guard = self.records.write().await;
        let Some(current) = guard.get(&id).filter(|r| r.owner_id == owner_id).cloned() else {
            return Ok(None);
        };
        if status != RecipeStatus::Failed && has_active_dedup_conflict(&guard, &current, Some(id)) {
            return Err(RepoError::DuplicateRecipe);
        }
        let recipe = guard.get_mut(&id).expect("checked above");

        recipe.status = status;
        recipe.updated_at = next_updated_at(recipe.updated_at);

        Ok(Some(recipe.clone()))
    }

    async fn patch(
        &self,
        owner_id: &str,
        id: Uuid,
        patch: RecipePatch,
    ) -> Result<Option<Recipe>, RepoError> {
        patch.validate()?;

        let mut guard = self.records.write().await;
        let Some(recipe) = guard.get_mut(&id).filter(|r| r.owner_id == owner_id) else {
            return Ok(None);
        };
        if matches!(
            recipe.status,
            RecipeStatus::Processing | RecipeStatus::Enriching
        ) && patch.touches_extracted_fields()
        {
            return Err(RepoError::Conflict(
                "cannot modify extracted recipe fields while AI extraction is in progress"
                    .to_string(),
            ));
        }

        let now = next_updated_at(recipe.updated_at);
        patch.apply_to(recipe, now)?;
        Ok(Some(recipe.clone()))
    }

    async fn delete(&self, owner_id: &str, id: Uuid) -> Result<bool, RepoError> {
        let mut guard = self.records.write().await;
        let matches = guard.get(&id).is_some_and(|r| r.owner_id == owner_id);
        if matches {
            guard.remove(&id);
            Ok(true)
        } else {
            Ok(false)
        }
    }
}
