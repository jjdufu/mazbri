use mazbri_core::validation::BoundedVec;
use mazbri_core::validation::limits;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
pub const MAX_PAGE_SIZE: u32 = limits::MAX_PAGE_SIZE;
#[derive(Debug, Deserialize, Clone, TS)]
#[ts(export_to = "list_params.ts")]
#[serde(deny_unknown_fields)]
pub struct ListParams {
    #[serde(default = "default_page")]
    pub page: u32,
    #[serde(default = "default_page_size")]
    pub page_size: u32,
    pub status: Option<String>,
    /// Free-text keyword. Canonical query name is `q`.
    #[serde(default)]
    pub q: Option<String>,
    /// JSON array of `{field,op,value}` list filters (List Query contract).
    #[serde(default)]
    pub filters: Option<String>,
}
impl ListParams {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn validate(&self) -> Result<(), String> {
        if self.page_size == 0 {
            Err("page_size 必须大于 0".to_string())
        } else if self.page_size > MAX_PAGE_SIZE {
            Err(format!(
                "page_size 超过最大限制: {} > {}",
                self.page_size, MAX_PAGE_SIZE
            ))
        } else {
            Ok(())
        }
    }
    #[must_use]
    pub fn capped_page_size(&self) -> u32 {
        self.page_size.clamp(1, MAX_PAGE_SIZE)
    }
    #[must_use]
    pub fn offset(&self) -> u64 {
        limits::pagination_offset(self.page, self.capped_page_size())
    }
}
fn default_page() -> u32 {
    1
}
fn default_page_size() -> u32 {
    20
}
#[derive(Debug, Deserialize, TS)]
#[ts(export_to = "tenant.ts")]
#[serde(deny_unknown_fields)]
pub struct CreateTenantRequest {
    pub tenant_code: String,
    pub tenant_id: String,
    pub name: String,
    pub contact_person: Option<String>,
    pub contact_phone: Option<String>,
    pub contact_email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_expiration_secs: Option<i32>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetTenantEnabledRequest {
    pub enabled: bool,
    pub reason: Option<String>,
}
/// API key scope（存储与 JWT 统一使用 `api:*` 字面量）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize, TS)]
#[ts(export_to = "auth.ts")]
pub enum ApiScope {
    #[serde(rename = "api:read")]
    Read,
    #[serde(rename = "api:write")]
    Write,
    #[serde(rename = "api:admin")]
    Admin,
}
impl ApiScope {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "api:read",
            Self::Write => "api:write",
            Self::Admin => "api:admin",
        }
    }
}
#[derive(Debug, Deserialize, TS)]
#[ts(export_to = "auth.ts")]
#[serde(deny_unknown_fields)]
pub struct CreateApiKeyRequest {
    #[ts(as = "Vec<ApiScope>")]
    pub scopes: BoundedVec<ApiScope, { limits::MAX_API_KEY_SCOPES }>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub expires_days: Option<i64>,
}
impl CreateApiKeyRequest {
    /// # Errors
    ///
    /// 过期天数不在 `[1, 3650]` 范围内时返回错误说明。
    pub fn validate(&self) -> Result<(), String> {
        if let Some(days) = self.expires_days
            && !(1..=3650).contains(&days)
        {
            return Err("过期天数必须在 1 到 3650 天之间".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize, TS)]
#[ts(export_to = "auth.ts")]
#[serde(deny_unknown_fields)]
pub struct UpdateApiKeyRequest {
    #[serde(default = "default_renewal_days")]
    #[ts(type = "number | null")]
    pub expires_days: Option<i64>,
}
impl UpdateApiKeyRequest {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn validate(&self) -> Result<(), String> {
        if let Some(days) = self.expires_days
            && !(1..=3650).contains(&days)
        {
            return Err("续期天数必须在 1 到 3650 天之间".to_string());
        }
        Ok(())
    }
}
/// 续期请求未给出 `expires_days` 时的默认值；显式 `null` 表示永不过期。
const DEFAULT_RENEWAL_DAYS: Option<i64> = Some(365);
fn default_renewal_days() -> Option<i64> {
    DEFAULT_RENEWAL_DAYS
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddToWhitelistRequest {
    pub ip_addresses: BoundedVec<String, { limits::MAX_IP_ADDRESSES }>,
    pub description: Option<String>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevokeAccessRequest {
    pub tenant_code: String,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantAccessRequest {
    pub tenant_code: String,
    #[serde(default)]
    pub config: Option<mazbri_product::model::TenantProductConfig>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminLoginRequest {
    pub username: String,
    pub password: String,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FirstLoginChangePasswordRequest {
    pub username: String,
    pub current_password: String,
    pub new_password: String,
    pub new_username: Option<String>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangePasswordRequest {
    pub current_password: String,
    pub new_password: String,
    pub confirm_password: String,
}
#[derive(Debug, Serialize, Deserialize, TS)]
#[ts(export_to = "auth.ts", optional_fields)]
pub struct AdminUser {
    pub id: String,
    pub username: String,
    pub role: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_expiry_warning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_expires_in_days: Option<i64>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemSettingsUpdate {
    pub site_name: Option<String>,
    /// 租户调用的 API 网关根地址（向导 curl / 联调示例，非管理后台 URL）
    pub tenant_gateway_url: Option<String>,
    pub enable_audit_log: Option<bool>,
    pub watermark_visible: Option<bool>,
    pub session_timeout: Option<i64>,
    pub token_rate_limit_qps: Option<u64>,
    pub token_rate_limit_burst: Option<u64>,
}
#[derive(Debug, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct AdminLogoutRequest {
    /// Optional refresh token to revoke alongside the access token.
    pub refresh_token: Option<String>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminUnlockRequest {
    pub password: String,
}
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct AdminListParams {
    #[serde(default = "default_page")]
    pub page: u32,
    #[serde(default = "default_page_size")]
    pub page_size: u32,
    pub role: Option<String>,
    pub status: Option<String>,
    #[serde(default)]
    pub q: Option<String>,
    /// JSON array of `{field,op,value}` list filters.
    #[serde(default)]
    pub filters: Option<String>,
}
impl AdminListParams {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn validate(&self) -> Result<(), String> {
        if self.page_size == 0 {
            Err("page_size 必须大于 0".to_string())
        } else if self.page_size > MAX_PAGE_SIZE {
            Err(format!(
                "page_size 超过最大限制: {} > {}",
                self.page_size, MAX_PAGE_SIZE
            ))
        } else {
            Ok(())
        }
    }
    #[must_use]
    pub fn capped_page_size(&self) -> u32 {
        self.page_size.clamp(1, MAX_PAGE_SIZE)
    }
    #[must_use]
    pub fn offset(&self) -> u64 {
        limits::pagination_offset(self.page, self.capped_page_size())
    }
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateAdminRequest {
    pub username: String,
    pub display_name: String,
    pub email: Option<String>,
    pub password: String,
    pub role: String,
    /// 仅超级管理员可为其他用户设置；创建时目标不能是 `R_ADMIN`。
    #[serde(default)]
    pub mfa_required: bool,
    #[serde(default = "default_force_password_reset")]
    pub force_password_reset: bool,
    #[serde(default)]
    pub payload_access_enabled: bool,
}
fn default_force_password_reset() -> bool {
    true
}
#[derive(Debug, Deserialize, TS)]
#[ts(export_to = "auth.ts", optional_fields)]
#[serde(deny_unknown_fields)]
pub struct UpdateAdminRequest {
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub role: Option<String>,
    /// 仅超级管理员可为其他非超管用户设置/清除。
    pub mfa_required: Option<bool>,
    pub force_password_reset: Option<bool>,
    pub payload_access_enabled: Option<bool>,
}
#[derive(Debug, Deserialize, TS)]
#[ts(export_to = "auth.ts", optional_fields)]
#[serde(deny_unknown_fields)]
pub struct ResetPasswordRequest {
    pub new_password: String,
    #[serde(default)]
    pub force_password_reset: Option<bool>,
}
#[derive(Debug, Deserialize, TS)]
#[ts(export_to = "auth.ts")]
#[serde(deny_unknown_fields)]
pub struct SetAdminStatusRequest {
    pub is_active: bool,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MfaSetupRequest {
    pub current_password: String,
    #[serde(default)]
    pub totp_issuer: Option<String>,
}
#[derive(Debug, Serialize)]
pub struct MfaSetupResponse {
    pub secret: String,
    pub qr_code_url: String,
    pub backup_codes: Vec<String>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MfaEnableRequest {
    pub totp_code: String,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MfaVerifyRequest {
    pub temp_token: String,
    pub totp_code: Option<String>,
    pub backup_code: Option<String>,
}
#[derive(Debug, Serialize)]
pub struct MfaStatusResponse {
    pub enabled: bool,
    pub verified_at: Option<String>,
    pub backup_codes_remaining: usize,
}
#[derive(Debug, Serialize, TS)]
#[ts(export_to = "auth.ts")]
pub struct LoginResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<AdminUser>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(type = "number | null")]
    pub expires_in: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub mfa_required: bool,
    #[serde(default)]
    pub mfa_setup_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temp_token: Option<String>,
}
#[derive(Debug, Serialize)]
pub struct RegenerateBackupCodesResponse {
    pub backup_codes: Vec<String>,
}

/// 查询时间窗（相对当前时刻），与运维时间栏全量相对预设 1:1 对齐。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Deserialize, Serialize, TS)]
#[ts(export_to = "billing_ops.ts")]
pub enum OpsRange {
    #[serde(rename = "1m")]
    M1,
    #[serde(rename = "5m")]
    M5,
    #[serde(rename = "15m")]
    M15,
    #[serde(rename = "30m")]
    M30,
    #[default]
    #[serde(rename = "1h")]
    H1,
    #[serde(rename = "3h")]
    H3,
    #[serde(rename = "6h")]
    H6,
    #[serde(rename = "12h")]
    H12,
    #[serde(rename = "24h")]
    H24,
    #[serde(rename = "3d")]
    D3,
    #[serde(rename = "7d")]
    D7,
    #[serde(rename = "15d")]
    D15,
    #[serde(rename = "30d")]
    D30,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, TS)]
#[ts(export_to = "billing_ops.ts")]
#[serde(rename_all = "snake_case")]
pub enum FailureQueueKind {
    Failures,
    DeadLetters,
}

#[derive(Debug, Deserialize, TS)]
#[ts(export_to = "billing_ops.ts", optional_fields)]
#[serde(deny_unknown_fields)]
pub struct OpsFailuresQuery {
    #[serde(default)]
    pub range: OpsRange,
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub failed_offset: Option<u32>,
    #[serde(default)]
    pub dlq_offset: Option<u32>,
    #[serde(default)]
    pub queue: Option<FailureQueueKind>,
}

/// 告警事件列表查询参数。
#[derive(Debug, Clone, Default, Deserialize, TS)]
#[ts(export_to = "alerts.ts", optional_fields)]
#[serde(deny_unknown_fields)]
pub struct EventListQuery {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub severity: Option<String>,
    #[serde(default)]
    pub rule_id: Option<mazbri_core::sqlx::types::Uuid>,
    #[serde(default)]
    pub event_id: Option<mazbri_core::sqlx::types::Uuid>,
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub rule_name: Option<String>,
    #[serde(default)]
    pub page: Option<u32>,
    #[serde(default)]
    pub page_size: Option<u32>,
    /// 默认 false：业务列表剔除 `labels.seed`（dev19-mock 等演示种子）。
    /// 仅超级管理员诊断可在 handler 层置 true。
    #[serde(default)]
    pub include_seed: bool,
}
