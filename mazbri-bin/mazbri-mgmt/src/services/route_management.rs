use crate::audit::{AuditAction, AuditLogRequest, AuditResourceType, AuditService};
use crate::error::ApiError;
use crate::handlers::types::ListParams;
use crate::repositories::route_management as repo;
use crate::repositories::supplier as supplier_repo;
use crate::services::ssrf;
use crate::services::upstream_connector::{
    guard_channel_origin_pinning, guard_privileged_tls_mutation,
    reject_client_enc_in_channel_config,
};
use mazbri_core::net::ssrf::SsrfChecker;
use mazbri_core::{RootMaterialKeyring, SECRET_OWNER_KIND_CHANNEL, UpstreamTlsSpec};
use mazbri_core::{
    mask_channel_config_secrets, merge_channel_config_secrets, upsert_egress_in_channel_config,
    validate_channel_config_if_egress,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
const MAX_PAGE_SIZE: u32 = 100;

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteRuleListParams {
    #[serde(default = "default_page")]
    pub page: u32,
    #[serde(default = "default_page_size")]
    pub page_size: u32,
    #[serde(default)]
    pub q: Option<String>,
    pub tenant_id: Option<uuid::Uuid>,
    pub product_id: Option<uuid::Uuid>,
    pub status: Option<String>,
    /// JSON array of `{field,op,value}` list filters.
    #[serde(default)]
    pub filters: Option<String>,
}
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateChannelRequest {
    pub supplier_id: uuid::Uuid,
    pub channel_code: String,
    pub name: String,
    pub path_prefix: String,
    #[serde(default)]
    pub cost_price: Decimal,
    #[serde(default)]
    pub qps_limit: i32,
    #[serde(default = "empty_json_object")]
    pub config: serde_json::Value,
}
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateChannelRequest {
    #[serde(default)]
    pub supplier_id: Option<uuid::Uuid>,
    #[serde(default)]
    pub channel_code: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub path_prefix: Option<String>,
    #[serde(default)]
    pub cost_price: Option<Decimal>,
    #[serde(default)]
    pub qps_limit: Option<i32>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub config: Option<serde_json::Value>,
}
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRouteRuleRequest {
    #[serde(default)]
    pub tenant_id: Option<uuid::Uuid>,
    pub product_id: uuid::Uuid,
    #[serde(default = "default_priority")]
    pub priority: i32,
    #[serde(default = "default_active_status")]
    pub status: String,
    #[serde(default = "empty_json_object")]
    pub metadata: serde_json::Value,
    pub channel_id: uuid::Uuid,
    #[serde(default = "default_initial_timeout_ms")]
    pub timeout_ms: i32,
    #[serde(default = "default_initial_max_retries")]
    pub max_retries: i32,
}
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateRouteRuleRequest {
    #[serde(default)]
    pub tenant_id: Option<uuid::Uuid>,
    #[serde(default)]
    pub product_id: Option<uuid::Uuid>,
    #[serde(default)]
    pub priority: Option<i32>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
}
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwitchConditionPayload {
    #[serde(default = "default_switch_max_retries")]
    pub max_retries: u32,
    #[serde(default = "default_switch_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_switch_true")]
    pub switch_on_timeout: bool,
    #[serde(default = "default_switch_true")]
    pub switch_on_bad_gateway: bool,
    #[serde(default)]
    pub switch_on_internal_error: bool,
    #[serde(default)]
    pub switch_on_status_codes: Vec<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl Default for SwitchConditionPayload {
    fn default() -> Self {
        Self {
            max_retries: default_switch_max_retries(),
            timeout_ms: default_switch_timeout_ms(),
            switch_on_timeout: true,
            switch_on_bad_gateway: true,
            switch_on_internal_error: false,
            switch_on_status_codes: Vec::new(),
            description: None,
        }
    }
}

impl SwitchConditionPayload {
    /// # Errors
    ///
    /// 参数越界时返回校验错误。
    pub fn validate(&self) -> Result<(), ApiError> {
        if self.timeout_ms == 0 {
            return Err(ApiError::validation(
                "Switch condition timeout_ms must be greater than 0".to_string(),
            ));
        }
        if self
            .switch_on_status_codes
            .iter()
            .any(|code| !(100..=599).contains(code))
        {
            return Err(ApiError::validation(
                "Switch condition switch_on_status_codes must be valid HTTP status codes (100-599)"
                    .to_string(),
            ));
        }
        if let Some(desc) = &self.description
            && desc.len() > 500
        {
            return Err(ApiError::validation(
                "Switch condition description must be at most 500 characters".to_string(),
            ));
        }
        Ok(())
    }

    /// # Errors
    ///
    /// 序列化失败时返回内部错误。
    pub fn to_json_value(&self) -> Result<serde_json::Value, ApiError> {
        serde_json::to_value(self)
            .map_err(|e| ApiError::internal(format!("Failed to serialize switch_condition: {e}")))
    }
}

const fn default_switch_max_retries() -> u32 {
    1
}
const fn default_switch_timeout_ms() -> u64 {
    3000
}
const fn default_switch_true() -> bool {
    true
}

#[derive(Debug, Default)]
pub enum PatchField<T> {
    #[default]
    Unchanged,
    Set(Option<T>),
}

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for PatchField<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Option::<T>::deserialize(deserializer).map(Self::Set)
    }
}

impl<T> PatchField<T> {
    fn as_value(&self) -> Option<&T> {
        match self {
            Self::Unchanged => None,
            Self::Set(v) => v.as_ref(),
        }
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRouteBindingRequest {
    pub channel_id: uuid::Uuid,
    pub channel_order: i32,
    #[serde(default)]
    pub switch_condition: SwitchConditionPayload,
    #[serde(default)]
    pub weight: PatchField<i32>,
    #[serde(default)]
    pub version_tag: PatchField<String>,
}
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateRouteBindingRequest {
    #[serde(default)]
    pub channel_id: Option<uuid::Uuid>,
    #[serde(default)]
    pub channel_order: Option<i32>,
    #[serde(default)]
    pub switch_condition: Option<SwitchConditionPayload>,
    #[serde(default)]
    pub weight: PatchField<i32>,
    #[serde(default)]
    pub version_tag: PatchField<String>,
}
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmergencySwitchRequest {
    pub channel_id: uuid::Uuid,
    pub reason: String,
}
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmergencyRecoverRequest {
    #[serde(default)]
    pub primary_channel_id: Option<uuid::Uuid>,
    #[serde(default)]
    pub reason: Option<String>,
}
fn default_page() -> u32 {
    1
}
fn default_page_size() -> u32 {
    20
}
fn default_priority() -> i32 {
    100
}
fn default_active_status() -> String {
    "active".to_string()
}
fn empty_json_object() -> serde_json::Value {
    serde_json::json!({})
}
fn default_initial_timeout_ms() -> i32 {
    3000
}
fn default_initial_max_retries() -> i32 {
    1
}
fn validate_code(field: &str, value: &str) -> Result<(), ApiError> {
    if value.is_empty() || value.len() > 100 {
        return Err(ApiError::validation(format!(
            "{field} 长度必须在 1 到 100 个字符之间"
        )));
    }
    if let Some(first_char) = value.chars().next()
        && !first_char.is_ascii_uppercase()
    {
        return Err(ApiError::validation(format!("{field} 必须以大写字母开头")));
    }
    if !value
        .chars()
        .all(|c| c.is_ascii_uppercase() || c == '-' || c.is_ascii_digit())
    {
        return Err(ApiError::validation(format!(
            "{field} 只允许包含大写字母、数字和连字符"
        )));
    }
    Ok(())
}
fn validate_name(value: &str) -> Result<(), ApiError> {
    if value.is_empty() || value.len() > 255 {
        return Err(ApiError::validation(
            "名称长度必须在 1 到 255 个字符之间".to_string(),
        ));
    }
    Ok(())
}
fn validate_status(value: &str) -> Result<(), ApiError> {
    let valid_statuses = ["active", "inactive", "suspended"];
    if !valid_statuses.contains(&value) {
        return Err(ApiError::validation("状态值无效".to_string()));
    }
    Ok(())
}
fn validate_channel_values(
    path_prefix: Option<&str>,
    cost_price: Option<Decimal>,
    qps_limit: Option<i32>,
) -> Result<(), ApiError> {
    if let Some(value) = path_prefix {
        let trimmed = value.trim();
        if trimmed.is_empty() || trimmed.len() > 255 {
            return Err(ApiError::validation(
                "Path prefix length must be between 1 and 255 characters".to_string(),
            ));
        }
        if !trimmed.starts_with('/') {
            return Err(ApiError::validation(
                "Path prefix must start with /".to_string(),
            ));
        }
    }
    if let Some(price) = cost_price {
        if price < Decimal::ZERO {
            return Err(ApiError::validation(
                "Cost price must be greater than or equal to 0".to_string(),
            ));
        }
        if price.scale() > 6 || price >= Decimal::from(1_000_000_000_000_i64) {
            return Err(ApiError::validation(
                "成本价最多支持 12 位整数与 6 位小数".to_string(),
            ));
        }
    }
    if let Some(limit) = qps_limit
        && limit < 0
    {
        return Err(ApiError::validation(
            "QPS limit must be greater than or equal to 0".to_string(),
        ));
    }
    Ok(())
}
impl CreateChannelRequest {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn validate(&self) -> Result<(), ApiError> {
        validate_code("channel_code", &self.channel_code)?;
        validate_name(&self.name)?;
        validate_channel_values(
            Some(&self.path_prefix),
            Some(self.cost_price),
            Some(self.qps_limit),
        )?;
        mazbri_core::validate_channel_config_if_egress(&self.config)
            .map_err(|e| ApiError::validation(e.to_string()))?;
        Ok(())
    }
}
impl UpdateChannelRequest {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn validate(&self) -> Result<(), ApiError> {
        if let Some(value) = &self.channel_code {
            validate_code("channel_code", value)?;
        }
        if let Some(value) = &self.name {
            validate_name(value)?;
        }
        if let Some(value) = &self.status {
            validate_status(value)?;
        }
        validate_channel_values(self.path_prefix.as_deref(), self.cost_price, self.qps_limit)?;
        if let Some(ref cfg) = self.config {
            mazbri_core::validate_channel_config_if_egress(cfg)
                .map_err(|e| ApiError::validation(e.to_string()))?;
        }
        Ok(())
    }
}
impl CreateRouteRuleRequest {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn validate(&self) -> Result<(), ApiError> {
        if self.priority < 0 {
            return Err(ApiError::validation(
                "Priority must be greater than or equal to 0".to_string(),
            ));
        }
        validate_status(&self.status)?;
        if self.timeout_ms <= 0 {
            return Err(ApiError::validation(
                "timeout_ms must be greater than 0".to_string(),
            ));
        }
        if self.max_retries < 0 {
            return Err(ApiError::validation(
                "max_retries must be greater than or equal to 0".to_string(),
            ));
        }
        Ok(())
    }
}
impl UpdateRouteRuleRequest {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn validate(&self) -> Result<(), ApiError> {
        if let Some(priority) = self.priority
            && priority < 0
        {
            return Err(ApiError::validation(
                "Priority must be greater than or equal to 0".to_string(),
            ));
        }
        if let Some(value) = &self.status {
            validate_status(value)?;
        }
        Ok(())
    }
}
fn validate_binding_weight_and_tag(
    weight: Option<i32>,
    version_tag: Option<&str>,
) -> Result<(), ApiError> {
    if let Some(w) = weight
        && !(0..=100).contains(&w)
    {
        return Err(ApiError::validation(
            "Weight must be between 0 and 100".to_string(),
        ));
    }
    if let Some(tag) = version_tag
        && tag.trim().len() > 50
    {
        return Err(ApiError::validation(
            "Version tag must be at most 50 characters".to_string(),
        ));
    }
    Ok(())
}

impl CreateRouteBindingRequest {
    fn resolved_weight(&self) -> Option<i32> {
        match self.weight {
            PatchField::Unchanged => Some(100),
            PatchField::Set(v) => v,
        }
    }

    fn resolved_version_tag(&self) -> Option<&str> {
        match &self.version_tag {
            PatchField::Unchanged => Some("v1.0"),
            PatchField::Set(v) => v.as_deref(),
        }
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn validate(&self) -> Result<(), ApiError> {
        if self.channel_order < 1 {
            return Err(ApiError::validation(
                "Channel order must be greater than or equal to 1".to_string(),
            ));
        }
        validate_binding_weight_and_tag(self.resolved_weight(), self.resolved_version_tag())?;
        self.switch_condition.validate()
    }
}
impl UpdateRouteBindingRequest {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn validate(&self) -> Result<(), ApiError> {
        if let Some(order) = self.channel_order
            && order < 1
        {
            return Err(ApiError::validation(
                "Channel order must be greater than or equal to 1".to_string(),
            ));
        }
        validate_binding_weight_and_tag(
            self.weight.as_value().copied(),
            self.version_tag.as_value().map(String::as_str),
        )?;
        if let Some(value) = &self.switch_condition {
            value.validate()?;
        }
        Ok(())
    }
}
impl EmergencySwitchRequest {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn validate(&self) -> Result<(), ApiError> {
        if self.reason.trim().len() < 3 || self.reason.len() > 500 {
            return Err(ApiError::validation(
                "切换原因长度必须在 3 到 500 个字符之间".to_string(),
            ));
        }
        Ok(())
    }
}
async fn validate_and_encrypt_channel_config_if_egress(
    ssrf_checker: &SsrfChecker,
    raw: &serde_json::Value,
    keyring: Option<&RootMaterialKeyring>,
    channel_id: uuid::Uuid,
) -> Result<serde_json::Value, ApiError> {
    if let Some(mut spec) =
        validate_channel_config_if_egress(raw).map_err(|e| ApiError::validation(e.to_string()))?
    {
        if !spec.base_url.trim().is_empty() {
            ssrf::validate_public_http_url(ssrf_checker, &spec.base_url)
                .await
                .map_err(|e| ApiError::validation(format!("SSRF_BLOCKED: {e}")))?;
        }
        if let Some(token_url) = spec
            .auth
            .as_ref()
            .and_then(|a| a.token_url.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            ssrf::validate_public_http_url(ssrf_checker, token_url)
                .await
                .map_err(|e| ApiError::validation(format!("SSRF_BLOCKED token_url: {e}")))?;
        }
        spec.tls = spec.tls.take().and_then(UpstreamTlsSpec::normalized);
        let encrypted = if spec
            .tls
            .as_ref()
            .and_then(|t| t.client_key.as_deref())
            .is_some_and(|k| !k.trim().is_empty())
        {
            let kr = keyring.ok_or_else(|| {
                ApiError::internal("根密钥环未就绪，无法加密通道 TLS 私钥".to_string())
            })?;
            spec.encrypt_secrets_for_storage(kr, SECRET_OWNER_KIND_CHANNEL, &channel_id.to_string())
                .map_err(|e| ApiError::internal(format!("加密通道 TLS 私钥失败: {e}")))?
        } else {
            spec
        };
        upsert_egress_in_channel_config(raw, &encrypted)
            .map_err(|e| ApiError::validation(e.to_string()))
    } else {
        Ok(raw.clone())
    }
}

fn mask_channel_json_value(mut value: serde_json::Value) -> serde_json::Value {
    if let Some(cfg) = value.get("config").cloned() {
        value["config"] = mask_channel_config_secrets(cfg);
    }
    value
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_channels(
    pool: &PgPool,
    params: &ListParams,
) -> Result<serde_json::Value, ApiError> {
    let page_size = params.page_size.min(MAX_PAGE_SIZE);
    let offset = mazbri_core::validation::limits::pagination_offset_i64(params.page, page_size);
    let search_pattern = params
        .q
        .as_ref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(mazbri_core::config::contains_ilike_pattern);
    let filters = crate::list_query::parse_and_validate_filters(
        params.filters.as_deref(),
        &crate::list_query::channels_catalog(),
    )
    .map_err(|e| ApiError::validation(e.message))?;
    let total = repo::count_channels(
        pool,
        params.status.as_deref(),
        search_pattern.as_deref(),
        &filters,
    )
    .await
    .map_err(|e| ApiError::internal(format!("统计通道失败: {e}")))?;
    let mut channels = repo::list_channels(
        pool,
        params.status.as_deref(),
        search_pattern.as_deref(),
        &filters,
        i64::from(page_size),
        offset,
    )
    .await
    .map_err(|e| ApiError::internal(format!("获取通道列表失败: {e}")))?;
    for ch in &mut channels {
        ch.config = mask_channel_config_secrets(std::mem::take(&mut ch.config));
    }
    Ok(serde_json::json!(
        { "channels" : channels, "pagination" : pagination(params.page, page_size,
        total), }
    ))
}
pub struct CreateChannelArgs<'a> {
    pub pool: &'a PgPool,
    pub ssrf_checker: &'a SsrfChecker,
    pub keyring: Option<&'a RootMaterialKeyring>,
    pub audit: &'a AuditService,
    pub payload: &'a CreateChannelRequest,
    pub user_id: uuid::Uuid,
    pub is_super_admin: bool,
    pub client_ip: Option<String>,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn create_channel(args: CreateChannelArgs<'_>) -> Result<serde_json::Value, ApiError> {
    let CreateChannelArgs {
        pool,
        ssrf_checker,
        keyring,
        audit,
        payload,
        user_id,
        is_super_admin,
        client_ip,
    } = args;
    reject_client_enc_in_channel_config(&payload.config)?;
    payload.validate()?;
    guard_privileged_tls_mutation(Some(&payload.config), None, is_super_admin)?;
    let channel_id = uuid::Uuid::now_v7();
    let stored_config = validate_and_encrypt_channel_config_if_egress(
        ssrf_checker,
        &payload.config,
        keyring,
        channel_id,
    )
    .await?;
    ensure_supplier_active(pool, payload.supplier_id).await?;
    let row = repo::insert_channel(
        pool,
        repo::ChannelInsert {
            id: channel_id,
            supplier_id: payload.supplier_id,
            channel_code: &payload.channel_code,
            name: &payload.name,
            path_prefix: &payload.path_prefix,
            cost_price: payload.cost_price,
            qps_limit: payload.qps_limit,
            config: &stored_config,
        },
    )
    .await
    .map_err(|e| map_channel_write_db_error("创建通道失败", &e))?;
    let value = mask_channel_json_value(serde_json::to_value(&row).unwrap_or_default());
    audit.log(change_audit_log(
        user_id,
        AuditAction::ChannelCreate,
        AuditResourceType::Channel,
        row.id.to_string(),
        None,
        Some(value.clone()),
        client_ip,
    ));
    Ok(value)
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn get_channel(pool: &PgPool, id: &str) -> Result<serde_json::Value, ApiError> {
    let id = parse_uuid(id, "channel")?;
    let row = repo::find_channel_with_supplier_by_id(pool, id)
        .await
        .map_err(|e| ApiError::internal(format!("获取通道失败: {e}")))?
        .ok_or_else(|| ApiError::not_found("channel".to_string(), id.to_string()))?;
    let routes = repo::list_routes_for_channel(pool, id)
        .await
        .map_err(|e| ApiError::internal(format!("获取通道关联路由失败: {e}")))?;
    let mut value = mask_channel_json_value(serde_json::to_value(row).unwrap_or_default());
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "routes".to_string(),
            serde_json::to_value(routes).unwrap_or_default(),
        );
    }
    Ok(value)
}
pub struct UpdateChannelArgs<'a> {
    pub pool: &'a PgPool,
    pub ssrf_checker: &'a SsrfChecker,
    pub keyring: Option<&'a RootMaterialKeyring>,
    pub audit: &'a AuditService,
    pub id: &'a str,
    pub payload: &'a UpdateChannelRequest,
    pub user_id: uuid::Uuid,
    pub is_super_admin: bool,
    pub client_ip: Option<String>,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_channel(args: UpdateChannelArgs<'_>) -> Result<serde_json::Value, ApiError> {
    let pool = args.pool;
    let ssrf_checker = args.ssrf_checker;
    let audit = args.audit;
    let id = args.id;
    let payload = args.payload;
    let user_id = args.user_id;
    let is_super_admin = args.is_super_admin;
    let client_ip = args.client_ip;
    let id_uuid = parse_uuid(id, "channel")?;
    if let Some(ref raw_cfg) = payload.config {
        reject_client_enc_in_channel_config(raw_cfg)?;
    }
    let old = repo::find_channel_by_id(pool, id_uuid)
        .await
        .map_err(|e| ApiError::internal(format!("获取通道失败: {e}")))?
        .ok_or_else(|| ApiError::not_found("channel".to_string(), id_uuid.to_string()))?;
    guard_privileged_tls_mutation(payload.config.as_ref(), Some(&old.config), is_super_admin)?;
    let mut patched = UpdateChannelRequest {
        supplier_id: payload.supplier_id,
        channel_code: payload.channel_code.clone(),
        name: payload.name.clone(),
        path_prefix: payload.path_prefix.clone(),
        cost_price: payload.cost_price,
        qps_limit: payload.qps_limit,
        status: payload.status.clone(),
        config: payload.config.clone(),
    };
    if let Some(ref mut new_cfg) = patched.config {
        guard_channel_origin_pinning(new_cfg, &old.config)?;
        merge_channel_config_secrets(new_cfg, &old.config);
        guard_privileged_tls_mutation(Some(new_cfg), Some(&old.config), is_super_admin)?;
    }
    patched.validate()?;
    let stored_config = match patched.config.as_ref() {
        Some(cfg) => Some(
            validate_and_encrypt_channel_config_if_egress(ssrf_checker, cfg, args.keyring, id_uuid)
                .await?,
        ),
        None => None,
    };
    if let Some(supplier_id) = patched.supplier_id {
        ensure_supplier_active(pool, supplier_id).await?;
    }
    let row = repo::update_channel(
        pool,
        id_uuid,
        repo::ChannelUpdate {
            supplier_id: patched.supplier_id,
            channel_code: patched.channel_code.as_deref(),
            name: patched.name.as_deref(),
            path_prefix: patched.path_prefix.as_deref(),
            cost_price: patched.cost_price,
            qps_limit: patched.qps_limit,
            status: patched.status.as_deref(),
            config: stored_config.as_ref(),
        },
    )
    .await
    .map_err(|e| map_channel_write_db_error("更新通道失败", &e))?
    .ok_or_else(|| ApiError::not_found("channel".to_string(), id_uuid.to_string()))?;
    let old_value = mask_channel_json_value(serde_json::to_value(old).unwrap_or_default());
    let new_value = mask_channel_json_value(serde_json::to_value(&row).unwrap_or_default());
    audit.log(change_audit_log(
        user_id,
        AuditAction::ChannelUpdate,
        AuditResourceType::Channel,
        row.id.to_string(),
        Some(old_value),
        Some(new_value.clone()),
        client_ip,
    ));
    Ok(new_value)
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn delete_channel(
    pool: &PgPool,
    audit: &AuditService,
    id: &str,
    user_id: uuid::Uuid,
    is_super_admin: bool,
    client_ip: Option<String>,
) -> Result<serde_json::Value, ApiError> {
    let id = parse_uuid(id, "channel")?;
    let old = repo::find_channel_by_id(pool, id)
        .await
        .map_err(|e| ApiError::internal(format!("获取通道失败: {e}")))?
        .ok_or_else(|| ApiError::not_found("channel".to_string(), id.to_string()))?;
    guard_privileged_tls_mutation(None, Some(&old.config), is_super_admin)?;
    let binding_count = repo::count_route_bindings_for_channel(pool, id)
        .await
        .map_err(|e| ApiError::internal(format!("检查路由绑定失败: {e}")))?;
    if binding_count > 0 {
        return Err(ApiError::validation(
            "通道已绑定路由规则，请先解绑后再删除".to_string(),
        ));
    }
    repo::delete_channel(pool, id)
        .await
        .map_err(|e| ApiError::internal(format!("删除通道失败: {e}")))?;
    let old_value = mask_channel_json_value(serde_json::to_value(&old).unwrap_or_default());
    audit.log(change_audit_log(
        user_id,
        AuditAction::ChannelDelete,
        AuditResourceType::Channel,
        id.to_string(),
        Some(old_value),
        None,
        client_ip,
    ));
    Ok(serde_json::json!({ "message" : "通道删除成功", "id" : id }))
}
async fn ensure_supplier_active(pool: &PgPool, supplier_id: uuid::Uuid) -> Result<(), ApiError> {
    let supplier = supplier_repo::find_by_id(pool, supplier_id)
        .await
        .map_err(|e| ApiError::internal(format!("获取供应商失败: {e}")))?
        .ok_or_else(|| ApiError::not_found("supplier".to_string(), supplier_id.to_string()))?;
    if supplier.status != "active" {
        return Err(ApiError::validation(
            "供应商必须存在且处于启用状态".to_string(),
        ));
    }
    Ok(())
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_route_rules(
    pool: &PgPool,
    params: &RouteRuleListParams,
) -> Result<serde_json::Value, ApiError> {
    let page_size = params.page_size.min(MAX_PAGE_SIZE);
    let offset = mazbri_core::validation::limits::pagination_offset_i64(params.page, page_size);
    let filters = crate::list_query::parse_and_validate_filters(
        params.filters.as_deref(),
        &crate::list_query::routes_catalog(),
    )
    .map_err(|e| ApiError::validation(e.message))?;
    let total = repo::count_route_rules(
        pool,
        params.tenant_id,
        params.product_id,
        params.q.as_deref(),
        params.status.as_deref(),
        &filters,
    )
    .await
    .map_err(|e| ApiError::internal(format!("Failed to count route rules: {e}")))?;
    let route_rules = repo::list_route_rules(
        pool,
        repo::ListRouteRulesQuery {
            tenant_id: params.tenant_id,
            product_id: params.product_id,
            search: params.q.as_deref(),
            status: params.status.as_deref(),
            filters: &filters,
            page_size: i64::from(page_size),
            offset,
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("Failed to list route rules: {e}")))?;
    Ok(serde_json::json!(
        { "route_rules" : route_rules, "pagination" : pagination(params.page,
        page_size, total), }
    ))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn create_route_rule(
    pool: &PgPool,
    audit: &AuditService,
    payload: &CreateRouteRuleRequest,
    user_id: uuid::Uuid,
    client_ip: Option<String>,
) -> Result<serde_json::Value, ApiError> {
    payload.validate()?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| ApiError::internal(format!("Failed to begin transaction: {e}")))?;

    let row = sqlx::query_as::<_, repo::RouteRuleRow>(repo::INSERT_ROUTE_RULE_SQL)
        .bind(payload.tenant_id)
        .bind(payload.product_id)
        .bind(payload.priority)
        .bind(&payload.status)
        .bind(&payload.metadata)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to create route rule: {e}")))?;

    let switch_cond = serde_json::json!({
        "max_retries": payload.max_retries,
        "timeout_ms": payload.timeout_ms,
    });

    sqlx::query_as::<_, repo::RouteChannelBindingRow>(repo::INSERT_ROUTE_BINDING_SQL)
        .bind(row.id)
        .bind(payload.channel_id)
        .bind(1)
        .bind(&switch_cond)
        .bind(Some(100_i32))
        .bind(Some("v1.0"))
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to bind initial channel: {e}")))?;

    tx.commit()
        .await
        .map_err(|e| ApiError::internal(format!("Failed to commit transaction: {e}")))?;

    let value = serde_json::to_value(&row).unwrap_or_default();
    audit.log(change_audit_log(
        user_id,
        AuditAction::RouteRuleCreate,
        AuditResourceType::RouteRule,
        row.id.to_string(),
        None,
        Some(value.clone()),
        client_ip,
    ));
    Ok(value)
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn get_route_rule(pool: &PgPool, id: &str) -> Result<serde_json::Value, ApiError> {
    let id = parse_uuid(id, "route rule")?;
    let row = repo::find_route_rule_by_id(pool, id)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to get route rule: {e}")))?
        .ok_or_else(|| ApiError::not_found("route_rule".to_string(), id.to_string()))?;
    Ok(serde_json::to_value(row).unwrap_or_default())
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_route_rule(
    pool: &PgPool,
    audit: &AuditService,
    id: &str,
    payload: &UpdateRouteRuleRequest,
    user_id: uuid::Uuid,
    client_ip: Option<String>,
) -> Result<serde_json::Value, ApiError> {
    payload.validate()?;
    let id = parse_uuid(id, "route rule")?;
    let old = repo::find_route_rule_by_id(pool, id)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to get route rule: {e}")))?
        .ok_or_else(|| ApiError::not_found("route_rule".to_string(), id.to_string()))?;
    let row = repo::update_route_rule(
        pool,
        id,
        repo::RouteRuleUpdate {
            tenant_id: payload.tenant_id,
            product_id: payload.product_id,
            priority: payload.priority,
            status: payload.status.as_deref(),
            metadata: payload.metadata.as_ref(),
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("Failed to update route rule: {e}")))?
    .ok_or_else(|| ApiError::not_found("route_rule".to_string(), id.to_string()))?;
    let old_value = serde_json::to_value(old).unwrap_or_default();
    let new_value = serde_json::to_value(&row).unwrap_or_default();
    audit.log(change_audit_log(
        user_id,
        AuditAction::RouteRuleUpdate,
        AuditResourceType::RouteRule,
        row.id.to_string(),
        Some(old_value),
        Some(new_value.clone()),
        client_ip,
    ));
    Ok(new_value)
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn delete_route_rule(
    pool: &PgPool,
    audit: &AuditService,
    id: &str,
    user_id: uuid::Uuid,
    client_ip: Option<String>,
) -> Result<serde_json::Value, ApiError> {
    let id = parse_uuid(id, "route rule")?;
    let old = repo::find_route_rule_by_id(pool, id)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to get route rule: {e}")))?
        .ok_or_else(|| ApiError::not_found("route_rule".to_string(), id.to_string()))?;
    repo::delete_route_rule(pool, id)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to delete route rule: {e}")))?;
    let old_value = serde_json::to_value(old).unwrap_or_default();
    audit.log(change_audit_log(
        user_id,
        AuditAction::RouteRuleDelete,
        AuditResourceType::RouteRule,
        id.to_string(),
        Some(old_value),
        None,
        client_ip,
    ));
    Ok(serde_json::json!({ "message" : "Route rule deleted successfully", "id" : id }))
}
/// 锁定路由规则及其全部渠道绑定（`FOR UPDATE`）。
async fn lock_route_for_switch(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    route_rule_id: uuid::Uuid,
) -> Result<(repo::RouteRuleRow, Vec<repo::RouteChannelBindingRow>), ApiError> {
    let old_rule = sqlx::query_as::<_, repo::RouteRuleRow>(repo::LOCK_ROUTE_RULE_SQL)
        .bind(route_rule_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to lock route rule: {e}")))?
        .ok_or_else(|| ApiError::not_found("route_rule".to_string(), route_rule_id.to_string()))?;
    let old_bindings =
        sqlx::query_as::<_, repo::RouteChannelBindingRow>(repo::LOCK_ROUTE_BINDINGS_SQL)
            .bind(route_rule_id)
            .fetch_all(&mut **tx)
            .await
            .map_err(|e| ApiError::internal(format!("Failed to lock route bindings: {e}")))?;
    Ok((old_rule, old_bindings))
}

/// 移除非目标渠道 `switch_condition` 中的紧急切流临时键，完整保留其余路由条件字段。
fn strip_emergency_switch_condition(raw: &serde_json::Value) -> serde_json::Value {
    let mut cloned = raw.clone();
    if let Some(obj) = cloned.as_object_mut() {
        obj.remove("emergency");
        obj.remove("fail_fast");
        obj.remove("reason");
    }
    cloned
}

/// 紧急切换两阶段无冲突重排：
/// 第一阶段将当前规则下所有绑定暂置负序号避开 `UNIQUE(route_rule_id, channel_order)` 冲突；
/// 第二阶段将目标渠道置为 `1`、其余渠道按原相对顺序紧凑赋值为 `2..=N`，并清除非目标渠道的紧急元数据键。
async fn apply_emergency_binding_order(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    route_rule_id: uuid::Uuid,
    old_bindings: &[repo::RouteChannelBindingRow],
    payload: &EmergencySwitchRequest,
) -> Result<(), ApiError> {
    sqlx::query(
        "WITH numbered AS (
             SELECT id, row_number() OVER (ORDER BY channel_order ASC, id ASC) AS rn
             FROM route_channel_bindings
             WHERE route_rule_id = $1
         )
         UPDATE route_channel_bindings b
         SET channel_order = -numbered.rn::int
         FROM numbered
         WHERE b.id = numbered.id",
    )
    .bind(route_rule_id)
    .execute(&mut **tx)
    .await
    .map_err(|e| ApiError::internal(format!("Failed to stage route binding order: {e}")))?;

    let mut ordered: Vec<&repo::RouteChannelBindingRow> = old_bindings.iter().collect();
    ordered.sort_by_key(|b| (b.channel_order, b.id));

    let mut next_non_target_order: i32 = 2;
    for binding in ordered {
        let (new_order, switch_condition) = if binding.channel_id == payload.channel_id {
            let cond = merge_route_metadata(
                &binding.switch_condition,
                &serde_json::json!({
                    "emergency": true,
                    "fail_fast": true,
                    "reason": payload.reason.trim()
                }),
            );
            (1, cond)
        } else {
            let order = next_non_target_order;
            next_non_target_order = next_non_target_order.saturating_add(1);
            (
                order,
                strip_emergency_switch_condition(&binding.switch_condition),
            )
        };
        sqlx::query(
            "UPDATE route_channel_bindings
             SET channel_order = $2, switch_condition = $3, updated_at = NOW()
             WHERE id = $1",
        )
        .bind(binding.id)
        .bind(new_order)
        .bind(&switch_condition)
        .execute(&mut **tx)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to update route binding: {e}")))?;
    }
    Ok(())
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn emergency_switch_route(
    pool: &PgPool,
    audit: &AuditService,
    route_rule_id: &str,
    payload: &EmergencySwitchRequest,
    user_id: uuid::Uuid,
    actor_name: &str,
    client_ip: Option<String>,
) -> Result<serde_json::Value, ApiError> {
    payload.validate()?;
    let route_rule_id = parse_uuid(route_rule_id, "route rule")?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| ApiError::internal(format!("Failed to start emergency switch: {e}")))?;
    let (old_rule, old_bindings) = lock_route_for_switch(&mut tx, route_rule_id).await?;
    let target_binding = old_bindings
        .iter()
        .find(|binding| binding.channel_id == payload.channel_id)
        .ok_or_else(|| {
            ApiError::validation("channel_id is not bound to this route rule".to_string())
        })?;
    let existing_previous_orders = old_rule
        .metadata
        .get("emergency_switch")
        .filter(|v| v.get("enabled").and_then(serde_json::Value::as_bool) == Some(true))
        .and_then(|v| v.get("previous_orders"))
        .filter(|v| v.is_array())
        .cloned();
    let previous_orders = existing_previous_orders.unwrap_or_else(|| {
        let mut sorted: Vec<&repo::RouteChannelBindingRow> = old_bindings.iter().collect();
        sorted.sort_by_key(|b| (b.channel_order, b.id));
        serde_json::Value::Array(
            sorted
                .into_iter()
                .map(|b| {
                    serde_json::json!({
                        "binding_id": b.id,
                        "channel_id": b.channel_id,
                        "channel_order": b.channel_order,
                    })
                })
                .collect(),
        )
    });
    let emergency_metadata = serde_json::json!({
        "emergency_switch": {
            "enabled": true,
            "channel_id": payload.channel_id,
            "binding_id": target_binding.id,
            "reason": payload.reason.trim(),
            "operator": actor_name,
            "operator_id": user_id,
            "switched_at": chrono::Utc::now(),
            "previous_orders": previous_orders,
        }
    });
    let merged_metadata = merge_route_metadata(&old_rule.metadata, &emergency_metadata);
    let new_rule = sqlx::query_as::<_, repo::RouteRuleRow>(repo::UPDATE_EMERGENCY_ROUTE_RULE_SQL)
        .bind(route_rule_id)
        .bind(&merged_metadata)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to update route rule: {e}")))?;
    apply_emergency_binding_order(&mut tx, route_rule_id, &old_bindings, payload).await?;
    let new_bindings =
        sqlx::query_as::<_, repo::RouteChannelBindingRow>(repo::SELECT_ROUTE_BINDINGS_BY_RULE_SQL)
            .bind(route_rule_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| {
                ApiError::internal(format!("Failed to load updated route bindings: {e}"))
            })?;
    tx.commit()
        .await
        .map_err(|e| ApiError::internal(format!("Failed to commit emergency switch: {e}")))?;
    let old_value = serde_json::json!(
        { "route_rule" : old_rule, "bindings" : old_bindings, }
    );
    let new_value = serde_json::json!(
        { "route_rule" : new_rule, "bindings" : new_bindings, }
    );
    audit.log(AuditLogRequest {
        user_id: Some(user_id),
        action: AuditAction::RouteEmergencySwitch,
        resource_type: AuditResourceType::RouteRule,
        resource_id: Some(route_rule_id.to_string()),
        details: Some(serde_json::json!(
            { "reason" : payload.reason.trim(), "operator" : actor_name,
            "operator_id" : user_id, "ip_address" : client_ip,
            "selected_channel_id" : payload.channel_id, "old_route" : old_value,
            "new_route" : new_value, }
        )),
        ip_address: client_ip,
        old_value: Some(old_value),
        new_value: Some(new_value.clone()),
        ..Default::default()
    });
    Ok(serde_json::json!(
        { "message" : "Emergency switch applied", "route_rule_id" : route_rule_id,
        "selected_channel_id" : payload.channel_id, "route" : new_value, }
    ))
}

fn is_route_emergency_active(metadata: &serde_json::Value) -> bool {
    metadata
        .get("emergency_switch")
        .and_then(|v| v.get("enabled"))
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

fn strip_emergency_route_metadata(raw: &serde_json::Value) -> serde_json::Value {
    let mut cloned = raw.clone();
    if let Some(obj) = cloned.as_object_mut() {
        obj.remove("emergency_switch");
    }
    cloned
}

fn parse_saved_emergency_orders(
    metadata: &serde_json::Value,
) -> (
    std::collections::HashMap<uuid::Uuid, i32>,
    std::collections::HashMap<uuid::Uuid, i32>,
) {
    let mut saved_by_binding = std::collections::HashMap::<uuid::Uuid, i32>::new();
    let mut saved_by_channel = std::collections::HashMap::<uuid::Uuid, i32>::new();
    let Some(items) = metadata
        .get("emergency_switch")
        .and_then(|v| v.get("previous_orders"))
        .and_then(serde_json::Value::as_array)
    else {
        return (saved_by_binding, saved_by_channel);
    };
    for item in items {
        let Some(order) = item
            .get("channel_order")
            .and_then(serde_json::Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
        else {
            continue;
        };
        if let Some(bid) = item
            .get("binding_id")
            .and_then(serde_json::Value::as_str)
            .and_then(|s| uuid::Uuid::parse_str(s).ok())
        {
            saved_by_binding.insert(bid, order);
        }
        if let Some(cid) = item
            .get("channel_id")
            .and_then(serde_json::Value::as_str)
            .and_then(|s| uuid::Uuid::parse_str(s).ok())
        {
            saved_by_channel.entry(cid).or_insert(order);
        }
    }
    (saved_by_binding, saved_by_channel)
}

fn order_bindings_for_recovery<'a>(
    old_bindings: &'a [repo::RouteChannelBindingRow],
    saved_by_binding: &std::collections::HashMap<uuid::Uuid, i32>,
    saved_by_channel: &std::collections::HashMap<uuid::Uuid, i32>,
    primary_channel_id: Option<uuid::Uuid>,
) -> Vec<&'a repo::RouteChannelBindingRow> {
    let mut ordered: Vec<&repo::RouteChannelBindingRow> = old_bindings.iter().collect();
    if !saved_by_binding.is_empty() || !saved_by_channel.is_empty() {
        ordered.sort_by_key(|b| {
            let saved = saved_by_binding
                .get(&b.id)
                .copied()
                .or_else(|| saved_by_channel.get(&b.channel_id).copied())
                .unwrap_or(i32::MAX);
            (saved, b.channel_order, b.id)
        });
    } else if let Some(primary_id) = primary_channel_id {
        ordered.sort_by_key(|b| (i32::from(b.channel_id != primary_id), b.channel_order, b.id));
    } else {
        ordered.sort_by_key(|b| (b.channel_order, b.id));
    }
    ordered
}

async fn stage_and_restore_bindings(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    route_rule_id: uuid::Uuid,
    ordered: &[&repo::RouteChannelBindingRow],
) -> Result<(), ApiError> {
    sqlx::query(
        "WITH numbered AS (
             SELECT id, row_number() OVER (ORDER BY channel_order ASC, id ASC) AS rn
             FROM route_channel_bindings
             WHERE route_rule_id = $1
         )
         UPDATE route_channel_bindings b
         SET channel_order = -numbered.rn::int
         FROM numbered
         WHERE b.id = numbered.id",
    )
    .bind(route_rule_id)
    .execute(&mut **tx)
    .await
    .map_err(|e| ApiError::internal(format!("Failed to stage route binding order: {e}")))?;

    for (idx, binding) in ordered.iter().enumerate() {
        let new_order = i32::try_from(idx + 1).unwrap_or(i32::MAX);
        let cleaned_condition = strip_emergency_switch_condition(&binding.switch_condition);
        sqlx::query(
            "UPDATE route_channel_bindings
             SET channel_order = $2, switch_condition = $3, updated_at = NOW()
             WHERE id = $1",
        )
        .bind(binding.id)
        .bind(new_order)
        .bind(&cleaned_condition)
        .execute(&mut **tx)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to restore route binding: {e}")))?;
    }
    Ok(())
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn emergency_recover_route(
    pool: &PgPool,
    audit: &AuditService,
    route_rule_id: &str,
    payload: &EmergencyRecoverRequest,
    user_id: uuid::Uuid,
    actor_name: &str,
    client_ip: Option<String>,
) -> Result<serde_json::Value, ApiError> {
    let route_rule_id = parse_uuid(route_rule_id, "route rule")?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| ApiError::internal(format!("Failed to start emergency recover: {e}")))?;
    let (old_rule, old_bindings) = lock_route_for_switch(&mut tx, route_rule_id).await?;
    if !is_route_emergency_active(&old_rule.metadata) {
        return Err(ApiError::validation(
            "该路由未处于紧急切流状态，无需恢复".to_string(),
        ));
    }
    if let Some(primary_id) = payload.primary_channel_id
        && !old_bindings.iter().any(|b| b.channel_id == primary_id)
    {
        return Err(ApiError::validation(
            "primary_channel_id is not bound to this route rule".to_string(),
        ));
    }
    let (saved_by_binding, saved_by_channel) = parse_saved_emergency_orders(&old_rule.metadata);
    let ordered = order_bindings_for_recovery(
        &old_bindings,
        &saved_by_binding,
        &saved_by_channel,
        payload.primary_channel_id,
    );
    stage_and_restore_bindings(&mut tx, route_rule_id, &ordered).await?;

    let cleaned_metadata = strip_emergency_route_metadata(&old_rule.metadata);
    let new_rule = sqlx::query_as::<_, repo::RouteRuleRow>(repo::UPDATE_EMERGENCY_ROUTE_RULE_SQL)
        .bind(route_rule_id)
        .bind(&cleaned_metadata)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to recover route rule: {e}")))?;
    let new_bindings =
        sqlx::query_as::<_, repo::RouteChannelBindingRow>(repo::SELECT_ROUTE_BINDINGS_BY_RULE_SQL)
            .bind(route_rule_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| {
                ApiError::internal(format!("Failed to load recovered route bindings: {e}"))
            })?;
    tx.commit()
        .await
        .map_err(|e| ApiError::internal(format!("Failed to commit emergency recover: {e}")))?;

    let old_value = serde_json::json!({ "route_rule": old_rule, "bindings": old_bindings });
    let new_value = serde_json::json!({ "route_rule": new_rule, "bindings": new_bindings });
    audit.log(AuditLogRequest {
        user_id: Some(user_id),
        action: AuditAction::RouteEmergencyRecover,
        resource_type: AuditResourceType::RouteRule,
        resource_id: Some(route_rule_id.to_string()),
        details: Some(serde_json::json!({
            "reason": payload.reason.as_deref().map(str::trim),
            "operator": actor_name,
            "operator_id": user_id,
            "ip_address": client_ip,
            "primary_channel_id": payload.primary_channel_id,
            "old_route": old_value,
            "new_route": new_value,
        })),
        ip_address: client_ip,
        old_value: Some(old_value),
        new_value: Some(new_value.clone()),
        ..Default::default()
    });
    Ok(serde_json::json!({
        "message": "Emergency switch recovered",
        "route_rule_id": route_rule_id,
        "route": new_value,
    }))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_route_bindings(
    pool: &PgPool,
    route_rule_id: &str,
) -> Result<serde_json::Value, ApiError> {
    let route_rule_id = parse_uuid(route_rule_id, "route rule")?;
    let bindings = repo::list_route_bindings(pool, route_rule_id)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to list route bindings: {e}")))?;
    Ok(serde_json::json!({ "bindings" : bindings }))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn create_route_binding(
    pool: &PgPool,
    audit: &AuditService,
    route_rule_id: &str,
    payload: &CreateRouteBindingRequest,
    user_id: uuid::Uuid,
    client_ip: Option<String>,
) -> Result<serde_json::Value, ApiError> {
    payload.validate()?;
    let route_rule_id = parse_uuid(route_rule_id, "route rule")?;
    let switch_condition = payload.switch_condition.to_json_value()?;
    let normalized_tag = payload
        .resolved_version_tag()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let row = repo::insert_route_binding(
        pool,
        repo::RouteBindingInsert {
            route_rule_id,
            channel_id: payload.channel_id,
            channel_order: payload.channel_order,
            switch_condition: &switch_condition,
            weight: payload.resolved_weight(),
            version_tag: normalized_tag,
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("Failed to create route binding: {e}")))?;
    let value = serde_json::to_value(&row).unwrap_or_default();
    audit.log(change_audit_log(
        user_id,
        AuditAction::RouteChannelBindingCreate,
        AuditResourceType::RouteChannelBinding,
        row.id.to_string(),
        None,
        Some(value.clone()),
        client_ip,
    ));
    Ok(value)
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_route_binding(
    pool: &PgPool,
    audit: &AuditService,
    id: &str,
    payload: &UpdateRouteBindingRequest,
    user_id: uuid::Uuid,
    client_ip: Option<String>,
) -> Result<serde_json::Value, ApiError> {
    payload.validate()?;
    let id = parse_uuid(id, "route binding")?;
    let old = repo::find_route_binding_by_id(pool, id)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to get route binding: {e}")))?
        .ok_or_else(|| ApiError::not_found("route_channel_binding".to_string(), id.to_string()))?;
    let parent_rule = repo::find_route_rule_by_id(pool, old.route_rule_id)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to get route rule: {e}")))?;
    if parent_rule
        .as_ref()
        .is_some_and(|rule| is_route_emergency_active(&rule.metadata))
    {
        return Err(ApiError::validation(
            "路由当前处于紧急切流状态，请先执行“恢复常规”后再修改绑定".to_string(),
        ));
    }
    let switch_condition_json = payload
        .switch_condition
        .as_ref()
        .map(SwitchConditionPayload::to_json_value)
        .transpose()?;
    let weight_patch = match payload.weight {
        PatchField::Unchanged => None,
        PatchField::Set(v) => Some(v),
    };
    let normalized_tag = match &payload.version_tag {
        PatchField::Unchanged => None,
        PatchField::Set(opt) => Some(opt.as_deref().map(str::trim).filter(|s| !s.is_empty())),
    };
    let row = repo::update_route_binding(
        pool,
        id,
        repo::RouteBindingUpdate {
            channel_id: payload.channel_id,
            channel_order: payload.channel_order,
            switch_condition: switch_condition_json.as_ref(),
            weight: weight_patch,
            version_tag: normalized_tag,
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("Failed to update route binding: {e}")))?
    .ok_or_else(|| ApiError::not_found("route_channel_binding".to_string(), id.to_string()))?;
    let old_value = serde_json::to_value(old).unwrap_or_default();
    let new_value = serde_json::to_value(&row).unwrap_or_default();
    audit.log(change_audit_log(
        user_id,
        AuditAction::RouteChannelBindingUpdate,
        AuditResourceType::RouteChannelBinding,
        row.id.to_string(),
        Some(old_value),
        Some(new_value.clone()),
        client_ip,
    ));
    Ok(new_value)
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn delete_route_binding(
    pool: &PgPool,
    audit: &AuditService,
    id: &str,
    user_id: uuid::Uuid,
    client_ip: Option<String>,
) -> Result<serde_json::Value, ApiError> {
    let id = parse_uuid(id, "route binding")?;
    let old = repo::find_route_binding_by_id(pool, id)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to get route binding: {e}")))?
        .ok_or_else(|| ApiError::not_found("route_channel_binding".to_string(), id.to_string()))?;
    repo::delete_route_binding(pool, id)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to delete route binding: {e}")))?;
    let old_value = serde_json::to_value(old).unwrap_or_default();
    audit.log(change_audit_log(
        user_id,
        AuditAction::RouteChannelBindingDelete,
        AuditResourceType::RouteChannelBinding,
        id.to_string(),
        Some(old_value),
        None,
        client_ip,
    ));
    Ok(serde_json::json!(
        { "message" : "Route binding deleted successfully", "id" : id }
    ))
}
fn pagination(page: u32, page_size: u32, total: i64) -> serde_json::Value {
    let total_pages = mazbri_core::num::f64_to_u64(
        (mazbri_core::num::i64_to_f64(total) / f64::from(page_size)).ceil(),
    );
    serde_json::json!(
        { "page" : page, "page_size" : page_size, "total" : total, "total_pages" :
        total_pages, }
    )
}
fn parse_uuid(id: &str, resource: &str) -> Result<uuid::Uuid, ApiError> {
    uuid::Uuid::parse_str(id)
        .map_err(|e| ApiError::validation(format!("Invalid {resource} ID format: {e}")))
}
fn merge_route_metadata(
    existing: &serde_json::Value,
    patch: &serde_json::Value,
) -> serde_json::Value {
    let mut merged = existing.clone();
    if !merged.is_object() {
        merged = serde_json::json!({});
    }
    if let (Some(target), Some(source)) = (merged.as_object_mut(), patch.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
    merged
}
fn change_audit_log(
    user_id: uuid::Uuid,
    action: AuditAction,
    resource_type: AuditResourceType,
    resource_id: String,
    old_value: Option<serde_json::Value>,
    new_value: Option<serde_json::Value>,
    ip_address: Option<String>,
) -> AuditLogRequest {
    AuditLogRequest {
        user_id: Some(user_id),
        action,
        resource_type,
        resource_id: Some(resource_id),
        details: Some(serde_json::json!(
            { "change_summary" : { "has_old_value" : old_value.is_some(),
            "has_new_value" : new_value.is_some(), } }
        )),
        ip_address,
        old_value,
        new_value,
        ..Default::default()
    }
}

fn is_unique_violation_code(code: Option<&str>) -> bool {
    code == Some("23505")
}

fn map_channel_write_db_error(context: &str, err: &sqlx::Error) -> ApiError {
    if let sqlx::Error::Database(db_err) = err
        && is_unique_violation_code(db_err.code().as_deref())
    {
        return ApiError::validation("通道编码已存在".to_string());
    }
    ApiError::internal(format!("{context}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn channel_cost_price_accepts_micro_price_and_rejects_overflow() {
        let valid_micro = CreateChannelRequest {
            supplier_id: uuid::Uuid::nil(),
            channel_code: "CH-MICRO-1".to_string(),
            name: "微单价通道".to_string(),
            path_prefix: "/v1".to_string(),
            cost_price: Decimal::from_str("0.000050").expect("valid decimal"),
            qps_limit: 0,
            config: serde_json::json!({}),
        };
        assert!(valid_micro.validate().is_ok());

        let too_many_decimals = CreateChannelRequest {
            cost_price: Decimal::from_str("0.0000501").expect("valid decimal"),
            ..valid_micro
        };
        assert!(too_many_decimals.validate().is_err());

        let integer_overflow = CreateChannelRequest {
            supplier_id: uuid::Uuid::nil(),
            channel_code: "CH-MICRO-2".to_string(),
            name: "超长单价".to_string(),
            path_prefix: "/v1".to_string(),
            cost_price: Decimal::from_str("1000000000000.00").expect("valid decimal"),
            qps_limit: 0,
            config: serde_json::json!({}),
        };
        assert!(integer_overflow.validate().is_err());
    }

    #[test]
    fn unique_violation_code_matches_postgres_23505() {
        assert!(is_unique_violation_code(Some("23505")));
        assert!(!is_unique_violation_code(Some("23503")));
        assert!(!is_unique_violation_code(None));
    }

    #[test]
    fn strip_emergency_switch_condition_preserves_routing_fields() {
        let raw = serde_json::json!({
            "emergency": true,
            "fail_fast": true,
            "reason": "upstream outage",
            "max_retries": 2,
            "timeout_ms": 5000,
            "switch_on_timeout": true,
            "switch_on_status": [502, 503]
        });
        let cleaned = strip_emergency_switch_condition(&raw);
        assert!(cleaned.get("emergency").is_none());
        assert!(cleaned.get("fail_fast").is_none());
        assert!(cleaned.get("reason").is_none());
        assert_eq!(cleaned["max_retries"], 2);
        assert_eq!(cleaned["timeout_ms"], 5000);
        assert_eq!(cleaned["switch_on_timeout"], true);
        assert_eq!(cleaned["switch_on_status"], serde_json::json!([502, 503]));
    }
}
