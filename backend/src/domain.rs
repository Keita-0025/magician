use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;
use uuid::Uuid;

pub const DEFAULT_SERVINGS: f64 = 2.0;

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
}

impl RecipePatch {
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
        Ok(())
    }

    /// Applies validated patch fields onto an existing recipe and refreshes `updated_at`.
    pub fn apply_to(&self, recipe: &mut Recipe, now: DateTime<Utc>) -> Result<(), ValidationError> {
        self.validate()?;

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
