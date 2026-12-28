use std::fmt;
use std::str::FromStr;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;
use url::Url;
use uuid::Uuid;

pub const DEFAULT_SERVINGS: f64 = 2.0;
pub const MAX_COVER_IMAGE_LEN: usize = 300_000;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ValidationError {
    #[error("title must not be empty")]
    EmptyTitle,
    #[error("servings must be a finite number greater than 0")]
    InvalidServings,
    #[error("cook_time_minutes must not exceed {}", i32::MAX)]
    InvalidCookTime,
    #[error("ingredient amount must be a finite non-negative number")]
    InvalidIngredientAmount,
    #[error("cover_image must be an https:// URL or a base64 jpeg/png/webp data URL within {MAX_COVER_IMAGE_LEN} characters")]
    InvalidCoverImage,
    #[error("invalid recipe status: {0}")]
    InvalidStatus(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecipeStatus {
    Processing,
    Enriching,
    Ready,
    Failed,
}

impl RecipeStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Processing => "processing",
            Self::Enriching => "enriching",
            Self::Ready => "ready",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for RecipeStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RecipeStatus {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "processing" => Ok(Self::Processing),
            "enriching" => Ok(Self::Enriching),
            "ready" => Ok(Self::Ready),
            "failed" => Ok(Self::Failed),
            other => Err(ValidationError::InvalidStatus(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ingredient {
    pub name: String,
    #[serde(default)]
    pub amount: Option<f64>,
    #[serde(default)]
    pub unit: String,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecipeStep {
    pub order: u32,
    pub instruction: String,
    #[serde(default)]
    pub tip: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Recipe {
    pub id: Uuid,
    pub owner_id: String,
    pub title: String,
    pub summary: String,
    pub servings: f64,
    pub cook_time_minutes: Option<u32>,
    pub tags: Vec<String>,
    pub ingredients: Vec<Ingredient>,
    pub steps: Vec<RecipeStep>,
    pub source_url: Option<String>,
    pub source_author: Option<String>,
    #[serde(skip_serializing, default)]
    pub source_message_id: Option<String>,
    #[serde(skip_serializing, default)]
    pub source_content_id: Option<String>,
    #[serde(skip_serializing, default)]
    pub normalized_source_url: Option<String>,
    #[serde(skip_serializing, default)]
    pub source_fingerprint: Option<String>,
    #[serde(default)]
    pub cover_image: Option<String>,
    pub is_generated_recipe: bool,
    pub is_favorite: bool,
    pub memo: String,
    pub status: RecipeStatus,
    pub error_message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Recipe {
    /// Creates a new placeholder recipe in `processing` status while the AI pipeline runs.
    pub fn new_processing(
        owner_id: impl Into<String>,
        title: impl Into<String>,
        source_url: Option<String>,
        source_author: Option<String>,
    ) -> Self {
        let now = Utc::now();
        let title_str = title.into();
        let normalized_title = if title_str.trim().is_empty() {
            "レシピを解析中...".to_string()
        } else {
            title_str.trim().to_string()
        };

        Self {
            id: Uuid::new_v4(),
            owner_id: owner_id.into(),
            title: normalized_title,
            summary: String::new(),
            servings: DEFAULT_SERVINGS,
            cook_time_minutes: None,
            tags: Vec::new(),
            ingredients: Vec::new(),
            steps: Vec::new(),
            source_url,
            source_author,
            source_message_id: None,
            source_content_id: None,
            normalized_source_url: None,
            source_fingerprint: None,
            cover_image: None,
            is_generated_recipe: false,
            is_favorite: false,
            memo: String::new(),
            status: RecipeStatus::Processing,
            error_message: None,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn with_source_message_id(mut self, source_message_id: Option<String>) -> Self {
        self.source_message_id = source_message_id;
        self
    }

    pub fn with_dedup_keys(mut self, keys: crate::dedup::SourceDedupKeys) -> Self {
        self.source_content_id = keys.source_content_id;
        self.normalized_source_url = keys.normalized_source_url;
        self.source_fingerprint = keys.source_fingerprint;
        self
    }

    pub fn with_cover_image(mut self, cover_image: Option<String>) -> Self {
        self.cover_image = cover_image;
        self
    }
}

/// Validated structured output returned by the Gemini recipe extraction pipeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtractedRecipe {
    pub title: String,
    pub summary: String,
    pub servings: f64,
    pub cook_time_minutes: Option<u32>,
    pub tags: Vec<String>,
    pub ingredients: Vec<Ingredient>,
    pub steps: Vec<RecipeStep>,
    pub is_generated_recipe: bool,
    #[serde(default, skip_serializing)]
    pub cover_timestamp_seconds: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct RecipeFilter {
    pub q: Option<String>,
    pub tag: Option<String>,
    pub updated_since: Option<DateTime<Utc>>,
    pub favorite: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RecipePatch {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub servings: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub cook_time_minutes: Option<Option<u32>>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub ingredients: Option<Vec<Ingredient>>,
    #[serde(default)]
    pub steps: Option<Vec<RecipeStep>>,
    #[serde(default)]
    pub is_favorite: Option<bool>,
    #[serde(default)]
    pub memo: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub cover_image: Option<Option<String>>,
}

pub fn validate_cover_image(raw: &str) -> Result<String, ValidationError> {
    if raw.chars().any(char::is_control) {
        return Err(ValidationError::InvalidCoverImage);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_COVER_IMAGE_LEN {
        return Err(ValidationError::InvalidCoverImage);
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(ValidationError::InvalidCoverImage);
    }

    if trimmed
        .get(..8)
        .is_some_and(|head| head.eq_ignore_ascii_case("https://"))
    {
        let parsed = Url::parse(trimmed).map_err(|_| ValidationError::InvalidCoverImage)?;
        if parsed.scheme() != "https"
            || !parsed.has_host()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(ValidationError::InvalidCoverImage);
        }
        let normalized = parsed.to_string();
        if normalized.len() > MAX_COVER_IMAGE_LEN {
            return Err(ValidationError::InvalidCoverImage);
        }
        return Ok(normalized);
    }

    let Some((prefix, payload)) = trimmed.split_once(',') else {
        return Err(ValidationError::InvalidCoverImage);
    };
    let normalized_prefix = prefix.to_ascii_lowercase();
    if !matches!(
        normalized_prefix.as_str(),
        "data:image/jpeg;base64" | "data:image/png;base64" | "data:image/webp;base64"
    ) {
        return Err(ValidationError::InvalidCoverImage);
    }
    if payload.is_empty() {
        return Err(ValidationError::InvalidCoverImage);
    }
    let decoded = BASE64_STANDARD
        .decode(payload)
        .map_err(|_| ValidationError::InvalidCoverImage)?;
    if !has_valid_image_magic(&normalized_prefix, &decoded) {
        return Err(ValidationError::InvalidCoverImage);
    }

    let normalized = format!("{normalized_prefix},{payload}");
    if normalized.len() > MAX_COVER_IMAGE_LEN {
        return Err(ValidationError::InvalidCoverImage);
    }
    Ok(normalized)
}

fn has_valid_image_magic(normalized_prefix: &str, bytes: &[u8]) -> bool {
    match normalized_prefix {
        "data:image/jpeg;base64" => bytes.len() >= 3 && bytes[0..3] == [0xFF, 0xD8, 0xFF],
        "data:image/png;base64" => {
            bytes.len() >= 8 && bytes[0..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]
        }
        "data:image/webp;base64" => {
            bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP"
        }
        _ => false,
    }
}

impl RecipePatch {
    pub fn touches_extracted_fields(&self) -> bool {
        self.title.is_some()
            || self.summary.is_some()
            || self.servings.is_some()
            || self.cook_time_minutes.is_some()
            || self.tags.is_some()
            || self.ingredients.is_some()
            || self.steps.is_some()
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        if let Some(title) = &self.title {
            if title.trim().is_empty() {
                return Err(ValidationError::EmptyTitle);
            }
        }
        if let Some(servings) = self.servings {
            if !servings.is_finite() || servings <= 0.0 {
                return Err(ValidationError::InvalidServings);
            }
        }
        if let Some(Some(cook_time)) = self.cook_time_minutes {
            if cook_time > i32::MAX as u32 {
                return Err(ValidationError::InvalidCookTime);
            }
        }
        if let Some(ingredients) = &self.ingredients {
            for ing in ingredients {
                if let Some(amount) = ing.amount {
                    if !amount.is_finite() || amount < 0.0 {
                        return Err(ValidationError::InvalidIngredientAmount);
                    }
                }
            }
        }
        if let Some(Some(cover_image)) = &self.cover_image {
            validate_cover_image(cover_image)?;
        }
        Ok(())
    }

    /// Applies validated patch fields onto an existing recipe and refreshes `updated_at`.
    pub fn apply_to(&self, recipe: &mut Recipe, now: DateTime<Utc>) -> Result<(), ValidationError> {
        let validated_cover = match &self.cover_image {
            Some(Some(raw)) => Some(Some(validate_cover_image(raw)?)),
            Some(None) => Some(None),
            None => None,
        };
        if let Some(title) = &self.title {
            if title.trim().is_empty() {
                return Err(ValidationError::EmptyTitle);
            }
        }
        if let Some(servings) = self.servings {
            if !servings.is_finite() || servings <= 0.0 {
                return Err(ValidationError::InvalidServings);
            }
        }
        if let Some(Some(cook_time)) = self.cook_time_minutes {
            if cook_time > i32::MAX as u32 {
                return Err(ValidationError::InvalidCookTime);
            }
        }
        if let Some(ingredients) = &self.ingredients {
            for ing in ingredients {
                if let Some(amount) = ing.amount {
                    if !amount.is_finite() || amount < 0.0 {
                        return Err(ValidationError::InvalidIngredientAmount);
                    }
                }
            }
        }

        if let Some(title) = &self.title {
            recipe.title = title.trim().to_string();
        }
        if let Some(summary) = &self.summary {
            recipe.summary = summary.trim().to_string();
        }
        if let Some(servings) = self.servings {
            recipe.servings = servings;
        }
        if let Some(cook_time) = self.cook_time_minutes {
            recipe.cook_time_minutes = cook_time;
        }
        if let Some(tags) = &self.tags {
            recipe.tags = normalize_tags(tags);
        }
        if let Some(ingredients) = &self.ingredients {
            recipe.ingredients = ingredients
                .iter()
                .filter_map(|ing| {
                    let name = ing.name.trim();
                    if name.is_empty() {
                        return None;
                    }
                    Some(Ingredient {
                        name: name.to_string(),
                        amount: ing.amount,
                        unit: ing.unit.trim().to_string(),
                        note: clean_opt_str(ing.note.as_deref()),
                        group: clean_opt_str(ing.group.as_deref()),
                    })
                })
                .collect();
        }
        if let Some(steps) = &self.steps {
            recipe.steps = steps
                .iter()
                .filter_map(|s| {
                    let instruction = s.instruction.trim();
                    if instruction.is_empty() {
                        return None;
                    }
                    Some(RecipeStep {
                        order: 0,
                        instruction: instruction.to_string(),
                        tip: clean_opt_str(s.tip.as_deref()),
                    })
                })
                .enumerate()
                .map(|(idx, mut step)| {
                    step.order = (idx + 1) as u32;
                    step
                })
                .collect();
        }
        if let Some(fav) = self.is_favorite {
            recipe.is_favorite = fav;
        }
        if let Some(memo) = &self.memo {
            recipe.memo = memo.clone();
        }
        if let Some(cover_image) = validated_cover {
            recipe.cover_image = cover_image;
        }

        recipe.updated_at = now;
        Ok(())
    }
}

pub(crate) fn clean_opt_str(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub(crate) fn normalize_tags(tags: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for tag in tags {
        let trimmed = tag.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.iter().any(|existing: &String| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}
