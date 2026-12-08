use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;
#[derive(Debug, Clone, Default, FromRow, Serialize, Deserialize)]
pub struct ConfigEntry {
    pub id: Uuid,
    pub service_name: String,
    pub content: String,
    pub content_hash: Option<String>,
    #[serde(default)]
    pub is_sensitive: bool,
    pub updated_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct ConfigHistory {
    pub id: Uuid,
    pub config_id: Option<Uuid>,
    pub service_name: String,
    pub content: String,
    pub content_hash: Option<String>,
    #[serde(default)]
    pub is_sensitive: bool,
    pub version_number: i32,
    pub updated_by: String,
    pub created_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateConfigRequest {
    pub service_name: String,
    pub content: String,
    #[serde(default)]
    pub is_sensitive: bool,
    pub updated_by: String,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateConfigRequest {
    pub content: String,
    #[serde(default)]
    pub is_sensitive: Option<bool>,
    pub updated_by: String,
    #[serde(default)]
    pub expected_content_hash: Option<String>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchUpsertConfigItem {
    pub service_name: String,
    pub content: String,
    #[serde(default)]
    pub is_sensitive: Option<bool>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchUpsertConfigRequest {
    pub items: Vec<BatchUpsertConfigItem>,
    pub updated_by: String,
}
#[derive(Debug, Clone, Serialize)]
pub struct BatchUpsertConfigResponse {
    pub imported: u32,
    pub skipped: u32,
    pub imported_services: Vec<String>,
    pub skipped_services: Vec<String>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RollbackRequest {
    pub version: i32,
    pub updated_by: String,
}
#[derive(Debug, Clone, Serialize)]
pub struct ConfigEntryWithMeta {
    #[serde(flatten)]
    pub entry: ConfigEntry,
    pub version: i32,
}
#[derive(Debug, Clone, Serialize)]
pub struct ConfigSearchPage {
    pub items: Vec<ConfigEntryWithMeta>,
    pub total: i64,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigSearchQuery {
    /// Free-text / contains match on `service_name` (ILIKE).
    #[serde(default)]
    pub service_name: Option<String>,
    #[serde(default)]
    pub service_name_eq: Option<String>,
    /// Free-text / contains match on `updated_by` (ILIKE).
    #[serde(default)]
    pub updated_by: Option<String>,
    /// ISO-8601 / RFC3339 lower bound for `updated_at` (inclusive).
    #[serde(default)]
    pub updated_at_gte: Option<String>,
    /// ISO-8601 / RFC3339 upper bound for `updated_at` (inclusive).
    #[serde(default)]
    pub updated_at_lte: Option<String>,
    /// Free-text OR over `service_name` + `updated_by`.
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default = "default_search_limit")]
    pub limit: i64,
    #[serde(default)]
    pub offset: i64,
}
fn default_search_limit() -> i64 {
    50
}
