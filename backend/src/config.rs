use std::env;
use std::fmt;

/// Runtime configuration loaded from environment variables.
#[derive(Clone)]
pub struct AppConfig {
    pub port: u16,
    pub database_url: Option<String>,
    pub gemini_api_key: Option<String>,
    pub gemini_model: String,
    pub gemini_media_model: String,
    pub gemini_api_base: String,
    pub instagram_app_secret: Option<String>,
    pub instagram_verify_token: Option<String>,
    pub instagram_access_token: Option<String>,
    pub instagram_graph_api_base: String,
    pub instagram_owner_id: Option<String>,
    pub api_auth_token: Option<String>,
    pub app_base_url: String,
    pub default_owner_id: String,
    pub allowed_origins: Vec<String>,
    pub pipeline_concurrency: usize,
    pub media_max_bytes: usize,
    pub auto_cover_thumbnail: bool,
}

impl fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppConfig")
            .field("port", &self.port)
            .field("database_url", &redact_opt(&self.database_url))
            .field("gemini_api_key", &redact_opt(&self.gemini_api_key))
            .field("gemini_model", &self.gemini_model)
            .field("gemini_media_model", &self.gemini_media_model)
            .field("gemini_api_base", &self.gemini_api_base)
            .field(
                "instagram_app_secret",
                &redact_opt(&self.instagram_app_secret),
            )
            .field(
                "instagram_verify_token",
                &redact_opt(&self.instagram_verify_token),
            )
            .field(
                "instagram_access_token",
                &redact_opt(&self.instagram_access_token),
            )
            .field("instagram_graph_api_base", &self.instagram_graph_api_base)
            .field("instagram_owner_id", &self.instagram_owner_id)
            .field("api_auth_token", &redact_opt(&self.api_auth_token))
            .field("app_base_url", &self.app_base_url)
            .field("default_owner_id", &self.default_owner_id)
            .field("allowed_origins", &self.allowed_origins)
            .field("pipeline_concurrency", &self.pipeline_concurrency)
            .field("media_max_bytes", &self.media_max_bytes)
            .field("auto_cover_thumbnail", &self.auto_cover_thumbnail)
            .finish()
    }
}

fn redact_opt(value: &Option<String>) -> Option<&'static str> {
    value.as_ref().map(|_| "[REDACTED]")
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            port: 8080,
            database_url: None,
            gemini_api_key: None,
            gemini_model: "gemini-3.5-flash-lite".to_string(),
            gemini_media_model: "gemini-3.5-flash-lite".to_string(),
            gemini_api_base: "https://generativelanguage.googleapis.com/v1beta".to_string(),
            instagram_app_secret: None,
            instagram_verify_token: None,
            instagram_access_token: None,
            instagram_graph_api_base: "https://graph.facebook.com/v21.0".to_string(),
            instagram_owner_id: Some("default".to_string()),
            api_auth_token: None,
            app_base_url: "http://localhost:5173".to_string(),
            default_owner_id: "default".to_string(),
            allowed_origins: Vec::new(),
            pipeline_concurrency: 4,
            media_max_bytes: 14 * 1024 * 1024,
            auto_cover_thumbnail: true,
        }
    }
}

impl AppConfig {
    pub fn from_env() -> Self {
        Self::from_lookup(|key| env::var(key))
    }

    pub fn from_lookup<F>(get: F) -> Self
    where
        F: Fn(&str) -> Result<String, env::VarError>,
    {
        let mut cfg = Self::default();

        if let Some(port) = non_empty_lookup(&get, "PORT").and_then(|v| v.parse::<u16>().ok()) {
            cfg.port = port;
        }
        cfg.database_url = non_empty_lookup(&get, "DATABASE_URL");
        cfg.gemini_api_key = non_empty_lookup(&get, "GEMINI_API_KEY");

        if let Some(model) = non_empty_lookup(&get, "GEMINI_MODEL") {
            cfg.gemini_model = model.clone();
            cfg.gemini_media_model = model;
        }
        if let Some(media_model) = non_empty_lookup(&get, "GEMINI_MEDIA_MODEL") {
            cfg.gemini_media_model = media_model;
        }
        if let Some(base) = non_empty_lookup(&get, "GEMINI_API_BASE") {
            cfg.gemini_api_base = base.trim_end_matches('/').to_string();
        }

        cfg.instagram_app_secret = non_empty_lookup(&get, "INSTAGRAM_APP_SECRET");
        cfg.instagram_verify_token = non_empty_lookup(&get, "INSTAGRAM_VERIFY_TOKEN");
        cfg.instagram_access_token = non_empty_lookup(&get, "INSTAGRAM_ACCESS_TOKEN");
        cfg.api_auth_token = non_empty_lookup(&get, "API_AUTH_TOKEN");

        if let Some(base) = non_empty_lookup(&get, "INSTAGRAM_GRAPH_API_BASE") {
            cfg.instagram_graph_api_base = base.trim_end_matches('/').to_string();
        }
        if let Some(owner) = non_empty_lookup(&get, "DEFAULT_OWNER_ID") {
            cfg.default_owner_id = owner;
        }
        cfg.instagram_owner_id = match get("INSTAGRAM_OWNER_ID") {
            Ok(v) => {
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            Err(env::VarError::NotPresent) | Err(env::VarError::NotUnicode(_)) => {
                Some(cfg.default_owner_id.clone())
            }
        };
        if let Some(url) = non_empty_lookup(&get, "APP_BASE_URL") {
            cfg.app_base_url = url.trim_end_matches('/').to_string();
        }
        if let Some(origins) = non_empty_lookup(&get, "ALLOWED_ORIGINS") {
            cfg.allowed_origins = origins
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
        }
        if let Some(c) = non_empty_lookup(&get, "PIPELINE_CONCURRENCY")
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
        {
            cfg.pipeline_concurrency = c;
        }
        if let Some(max_bytes) = non_empty_lookup(&get, "MEDIA_MAX_BYTES")
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
        {
            cfg.media_max_bytes = max_bytes;
        }
        if let Some(auto_thumb) =
            non_empty_lookup(&get, "AUTO_COVER_THUMBNAIL").and_then(|v| parse_bool_flag(&v))
        {
            cfg.auto_cover_thumbnail = auto_thumb;
        }

        cfg
    }
}

fn parse_bool_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn non_empty_lookup<F>(get: &F, key: &str) -> Option<String>
where
    F: Fn(&str) -> Result<String, env::VarError>,
{
    get(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}
