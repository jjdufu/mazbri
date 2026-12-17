use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::types::Decimal;
use std::fmt;
use uuid::Uuid;
pub const PRODUCT_ID_PATTERN: &str = "^8\\d{9}$";
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductIdValidationError;
impl fmt::Display for ProductIdValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("product_id must match ^8\\d{9}$")
    }
}
impl std::error::Error for ProductIdValidationError {}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn validate_product_id(product_id: &str) -> Result<(), ProductIdValidationError> {
    let bytes = product_id.as_bytes();
    let is_valid =
        bytes.len() == 10 && bytes.first() == Some(&b'8') && bytes.iter().all(u8::is_ascii_digit);
    if is_valid {
        Ok(())
    } else {
        Err(ProductIdValidationError)
    }
}
fn default_cb_failure_threshold() -> i32 {
    5
}
fn default_cb_success_threshold() -> i32 {
    2
}
fn default_cb_cooldown_secs() -> i32 {
    30
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Product {
    pub id: Uuid,
    pub product_id: String,
    pub name: String,
    pub description: Option<String>,
    pub timeout_secs: i32,
    pub enabled: bool,
    #[serde(default)]
    pub cb_pro_enabled: bool,
    #[serde(default = "default_cb_failure_threshold")]
    pub cb_failure_threshold: i32,
    #[serde(default = "default_cb_success_threshold")]
    pub cb_success_threshold: i32,
    #[serde(default = "default_cb_cooldown_secs")]
    pub cb_cooldown_secs: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TenantProduct {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub product_id: Uuid,
    pub enabled: bool,
    pub custom_config: serde_json::Value,
    pub created_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CBProLatencySimulation {
    #[serde(default = "default_cbpro_latency_simulation_enabled")]
    pub latency_simulation_enabled: bool,
    #[serde(default = "default_cbpro_default_simulated_latency_ms")]
    pub default_simulated_latency_ms: u64,
    #[serde(default = "default_cbpro_latency_jitter_min_ms")]
    pub latency_jitter_min_ms: u64,
    #[serde(default = "default_cbpro_latency_jitter_max_ms")]
    pub latency_jitter_max_ms: u64,
    #[serde(default = "default_cbpro_max_simulated_delay_ms")]
    pub max_simulated_delay_ms: u64,
}
impl Default for CBProLatencySimulation {
    fn default() -> Self {
        Self {
            latency_simulation_enabled: default_cbpro_latency_simulation_enabled(),
            default_simulated_latency_ms: default_cbpro_default_simulated_latency_ms(),
            latency_jitter_min_ms: default_cbpro_latency_jitter_min_ms(),
            latency_jitter_max_ms: default_cbpro_latency_jitter_max_ms(),
            max_simulated_delay_ms: default_cbpro_max_simulated_delay_ms(),
        }
    }
}
/// Boolean flag serialized as JSON `bool` while keeping `CBProPolicyConfig` within `clippy::struct_excessive_bools`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicyBoolFlag(pub bool);

impl Default for PolicyBoolFlag {
    fn default() -> Self {
        Self(true)
    }
}

impl std::ops::Deref for PolicyBoolFlag {
    type Target = bool;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<bool> for PolicyBoolFlag {
    fn from(value: bool) -> Self {
        Self(value)
    }
}

impl Serialize for PolicyBoolFlag {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(self.0)
    }
}

impl<'de> Deserialize<'de> for PolicyBoolFlag {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        bool::deserialize(deserializer).map(Self)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CBProPolicyConfig {
    #[serde(default = "default_cbpro_mode")]
    pub mode: String,
    #[serde(default = "default_cbpro_base_ttl_secs")]
    pub base_ttl_secs: u64,
    #[serde(default = "default_cbpro_min_ttl_secs")]
    pub min_ttl_secs: u64,
    #[serde(default = "default_cbpro_max_ttl_secs")]
    pub max_ttl_secs: u64,
    #[serde(default = "default_cbpro_ttl_extend_step_secs")]
    pub ttl_extend_step_secs: u64,
    #[serde(default = "default_cbpro_ttl_extend_multiplier")]
    pub ttl_extend_multiplier: f64,
    #[serde(default = "default_cbpro_validate_every_hits")]
    pub validate_every_hits: u64,
    #[serde(default = "default_cbpro_max_validate_interval_secs")]
    pub max_validate_interval_secs: u64,
    #[serde(default = "default_cbpro_prevalidate_before_expiry_secs")]
    pub prevalidate_before_expiry_secs: u64,
    /// 延迟模拟参数（嵌套对象 `latency`）。
    #[serde(default)]
    pub latency: CBProLatencySimulation,
    #[serde(default = "default_cbpro_cacheable_methods")]
    pub cacheable_methods: Vec<String>,
    #[serde(default)]
    pub allow_body_cache: bool,
    #[serde(default = "default_cbpro_ignore_query_keys")]
    pub ignore_query_keys: Vec<String>,
    #[serde(default)]
    pub ignore_json_paths: Vec<String>,
    #[serde(default = "default_cbpro_shadow_validate_enabled")]
    pub shadow_validate_enabled: PolicyBoolFlag,
    #[serde(default = "default_cbpro_background_analysis_enabled")]
    pub background_analysis_enabled: bool,
    #[serde(default = "default_cbpro_vault_capture_mode")]
    pub vault_capture_mode: String,
    #[serde(default = "default_cbpro_vault_encryption")]
    pub vault_encryption: String,
    #[serde(default = "default_cbpro_tenant_isolated")]
    pub tenant_isolated: bool,
    #[serde(default)]
    pub fingerprint_fields: Vec<String>,
    #[serde(default)]
    pub cacheable_biz_rule: Option<mazbri_core::channel_egress::BodyMatchRule>,
    #[serde(default)]
    pub pdf_cache_url_jsonpath: Option<String>,
    #[serde(default = "default_cbpro_sim_delay_mode")]
    pub sim_delay_mode: String,
}
impl Default for CBProPolicyConfig {
    fn default() -> Self {
        Self {
            mode: default_cbpro_mode(),
            base_ttl_secs: default_cbpro_base_ttl_secs(),
            min_ttl_secs: default_cbpro_min_ttl_secs(),
            max_ttl_secs: default_cbpro_max_ttl_secs(),
            ttl_extend_step_secs: default_cbpro_ttl_extend_step_secs(),
            ttl_extend_multiplier: default_cbpro_ttl_extend_multiplier(),
            validate_every_hits: default_cbpro_validate_every_hits(),
            max_validate_interval_secs: default_cbpro_max_validate_interval_secs(),
            prevalidate_before_expiry_secs: default_cbpro_prevalidate_before_expiry_secs(),
            latency: CBProLatencySimulation::default(),
            cacheable_methods: default_cbpro_cacheable_methods(),
            allow_body_cache: false,
            ignore_query_keys: default_cbpro_ignore_query_keys(),
            ignore_json_paths: vec![],
            shadow_validate_enabled: default_cbpro_shadow_validate_enabled(),
            background_analysis_enabled: default_cbpro_background_analysis_enabled(),
            vault_capture_mode: default_cbpro_vault_capture_mode(),
            vault_encryption: default_cbpro_vault_encryption(),
            tenant_isolated: default_cbpro_tenant_isolated(),
            fingerprint_fields: vec![],
            cacheable_biz_rule: None,
            pdf_cache_url_jsonpath: None,
            sim_delay_mode: default_cbpro_sim_delay_mode(),
        }
    }
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateProductRequest {
    pub reservation_id: Uuid,
    pub name: String,
    pub description: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: i32,
    #[serde(default)]
    pub cb_pro_enabled: bool,
    #[serde(default = "default_cb_failure_threshold")]
    pub cb_failure_threshold: i32,
    #[serde(default = "default_cb_success_threshold")]
    pub cb_success_threshold: i32,
    #[serde(default = "default_cb_cooldown_secs")]
    pub cb_cooldown_secs: i32,
}
fn default_enabled() -> bool {
    true
}
fn default_timeout_secs() -> i32 {
    30
}
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateProductRequest {
    pub name: Option<String>,
    pub description: Option<String>,
    pub enabled: Option<bool>,
    pub timeout_secs: Option<i32>,
    pub cb_pro_enabled: Option<bool>,
    pub cb_failure_threshold: Option<i32>,
    pub cb_success_threshold: Option<i32>,
    pub cb_cooldown_secs: Option<i32>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantProductConfig {
    #[serde(default = "default_unit_price")]
    pub unit_price: String,
    #[serde(default = "default_currency")]
    pub currency: String,
    #[serde(default)]
    pub cb_pro_fallback: bool,
    #[serde(default)]
    pub cbpro: CBProPolicyConfig,
}
impl Default for TenantProductConfig {
    fn default() -> Self {
        Self {
            unit_price: default_unit_price(),
            currency: default_currency(),
            cb_pro_fallback: false,
            cbpro: CBProPolicyConfig::default(),
        }
    }
}
impl TenantProductConfig {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn validate(&self) -> Result<(), String> {
        if self.unit_price.is_empty()
            || self.unit_price.trim() != self.unit_price
            || self.unit_price.chars().any(char::is_whitespace)
        {
            return Err("unit_price must not be empty or contain whitespace".to_string());
        }
        if self.unit_price.starts_with('-') || self.unit_price.starts_with('+') {
            return Err("unit_price must be an unsigned non-negative decimal".to_string());
        }
        let price = Decimal::from_str_exact(&self.unit_price).map_err(|e| {
            format!(
                "unit_price '{}' is not a valid fixed-point decimal: {e}",
                self.unit_price
            )
        })?;
        if price < Decimal::ZERO {
            return Err("unit_price must be >= 0".to_string());
        }
        if price.scale() > 6 {
            return Err("unit_price must have at most 6 decimal places".to_string());
        }
        if price > Decimal::from(100_000) {
            return Err("unit_price must be <= 100000".to_string());
        }
        if self.currency != "CNY" {
            return Err("currency must be CNY".to_string());
        }
        validate_cbpro_policy_config(&self.cbpro)?;
        Ok(())
    }
}
fn default_unit_price() -> String {
    "0.001".to_string()
}
fn default_currency() -> String {
    "CNY".to_string()
}
fn default_cbpro_mode() -> String {
    "fallback_only".to_string()
}
fn default_cbpro_base_ttl_secs() -> u64 {
    300
}
fn default_cbpro_min_ttl_secs() -> u64 {
    60
}
fn default_cbpro_max_ttl_secs() -> u64 {
    3_600
}
fn default_cbpro_ttl_extend_step_secs() -> u64 {
    300
}
fn default_cbpro_ttl_extend_multiplier() -> f64 {
    1.5
}
fn default_cbpro_validate_every_hits() -> u64 {
    10
}
fn default_cbpro_max_validate_interval_secs() -> u64 {
    300
}
fn default_cbpro_prevalidate_before_expiry_secs() -> u64 {
    30
}
fn default_cbpro_latency_simulation_enabled() -> bool {
    true
}
fn default_cbpro_default_simulated_latency_ms() -> u64 {
    120
}
fn default_cbpro_latency_jitter_min_ms() -> u64 {
    0
}
fn default_cbpro_latency_jitter_max_ms() -> u64 {
    20
}
fn default_cbpro_max_simulated_delay_ms() -> u64 {
    1_000
}
fn default_cbpro_cacheable_methods() -> Vec<String> {
    vec!["GET".to_string()]
}
fn default_cbpro_ignore_query_keys() -> Vec<String> {
    vec!["seq".to_string()]
}
fn default_cbpro_shadow_validate_enabled() -> PolicyBoolFlag {
    PolicyBoolFlag(true)
}
fn default_cbpro_background_analysis_enabled() -> bool {
    true
}
fn default_cbpro_vault_capture_mode() -> String {
    "off".to_string()
}
fn default_cbpro_vault_encryption() -> String {
    "tenant_sealed".to_string()
}
fn default_cbpro_tenant_isolated() -> bool {
    true
}
fn default_cbpro_sim_delay_mode() -> String {
    "auto_quantile".to_string()
}

const MAX_CBPRO_TTL_SECS: u64 = 90 * 86_400;

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn validate_cbpro_policy_config(config: &CBProPolicyConfig) -> Result<(), String> {
    validate_cbpro_policy_enums_and_ttls(config)?;
    validate_cbpro_policy_rules_and_isolation(config)
}

fn validate_cbpro_policy_enums_and_ttls(config: &CBProPolicyConfig) -> Result<(), String> {
    let mode = config.mode.trim();
    if !matches!(mode, "disabled" | "fallback_only" | "cost_saving") {
        return Err("cbpro.mode must be one of disabled, fallback_only, cost_saving".to_string());
    }
    let vault_capture_mode = config.vault_capture_mode.trim();
    if !matches!(vault_capture_mode, "off" | "audit_only" | "audit_and_cbpro") {
        return Err(
            "cbpro.vault_capture_mode must be one of off, audit_only, audit_and_cbpro".to_string(),
        );
    }
    let vault_encryption = config.vault_encryption.trim();
    if !matches!(
        vault_encryption,
        "plain" | "tenant_sealed" | "platform_sealed"
    ) {
        return Err(
            "cbpro.vault_encryption must be one of plain, tenant_sealed, platform_sealed"
                .to_string(),
        );
    }
    let sim_delay_mode = config.sim_delay_mode.trim();
    if !matches!(sim_delay_mode, "off" | "auto_quantile" | "manual_range") {
        return Err(
            "cbpro.sim_delay_mode must be one of off, auto_quantile, manual_range".to_string(),
        );
    }
    if config.min_ttl_secs > config.max_ttl_secs {
        return Err("cbpro.max_ttl_secs must be >= cbpro.min_ttl_secs".to_string());
    }
    if config.max_ttl_secs > MAX_CBPRO_TTL_SECS {
        return Err(format!(
            "cbpro.max_ttl_secs must be <= {MAX_CBPRO_TTL_SECS}"
        ));
    }
    if !config.ttl_extend_multiplier.is_finite() || config.ttl_extend_multiplier < 1.0 {
        return Err("cbpro.ttl_extend_multiplier must be finite and >= 1.0".to_string());
    }
    if mode == "cost_saving" {
        if config.base_ttl_secs > MAX_CBPRO_TTL_SECS {
            return Err(format!(
                "cbpro.base_ttl_secs must be <= {MAX_CBPRO_TTL_SECS}"
            ));
        }
    } else if config.base_ttl_secs > 0
        && (config.base_ttl_secs < config.min_ttl_secs
            || config.base_ttl_secs > config.max_ttl_secs)
    {
        return Err(
            "cbpro.base_ttl_secs must be within [min_ttl_secs, max_ttl_secs] when non-zero"
                .to_string(),
        );
    }
    if config.validate_every_hits < 1 {
        return Err("cbpro.validate_every_hits must be at least 1".to_string());
    }
    if config.max_validate_interval_secs < 1 {
        return Err("cbpro.max_validate_interval_secs must be at least 1".to_string());
    }
    if config.latency.latency_jitter_max_ms < config.latency.latency_jitter_min_ms {
        return Err(
            "cbpro.latency.latency_jitter_max_ms must be >= cbpro.latency.latency_jitter_min_ms"
                .to_string(),
        );
    }
    if config.latency.max_simulated_delay_ms < config.latency.latency_jitter_max_ms {
        return Err(
            "cbpro.max_simulated_delay_ms must be >= cbpro.latency_jitter_max_ms".to_string(),
        );
    }
    if sim_delay_mode == "manual_range"
        && config.latency.latency_simulation_enabled
        && config
            .latency
            .default_simulated_latency_ms
            .saturating_add(config.latency.latency_jitter_max_ms)
            > config.latency.max_simulated_delay_ms
    {
        return Err(
            "cbpro.latency.default_simulated_latency_ms + latency_jitter_max_ms must be <= max_simulated_delay_ms"
                .to_string(),
        );
    }
    Ok(())
}

fn validate_cbpro_policy_rules_and_isolation(config: &CBProPolicyConfig) -> Result<(), String> {
    let vault_capture_mode = config.vault_capture_mode.trim();
    let vault_encryption = config.vault_encryption.trim();
    for (idx, raw_field) in config.fingerprint_fields.iter().enumerate() {
        let field = raw_field.trim();
        if field.starts_with("$.") {
            mazbri_core::json_path::validate_non_root_json_path(field)
                .map_err(|e| format!("cbpro.fingerprint_fields[{idx}] invalid JSONPath: {e}"))?;
        } else if let Some(key) = field
            .strip_prefix("query:")
            .or_else(|| field.strip_prefix("header:"))
        {
            let trimmed_key = key.trim();
            if trimmed_key.is_empty() || trimmed_key.chars().any(char::is_control) {
                return Err(format!(
                    "cbpro.fingerprint_fields[{idx}] query/header key must be non-empty without control chars"
                ));
            }
        } else {
            return Err(format!(
                "cbpro.fingerprint_fields[{idx}] must start with '$.', 'query:', or 'header:'"
            ));
        }
    }
    if let Some(rule) = &config.cacheable_biz_rule {
        mazbri_core::json_path::validate_non_root_json_path(&rule.path)
            .map_err(|e| format!("cbpro.cacheable_biz_rule.path invalid: {e}"))?;
        if rule.equals.is_empty() {
            return Err("cbpro.cacheable_biz_rule.equals must not be empty".to_string());
        }
    }
    if let Some(pdf_path) = &config.pdf_cache_url_jsonpath {
        mazbri_core::json_path::validate_non_root_json_path(pdf_path)
            .map_err(|e| format!("cbpro.pdf_cache_url_jsonpath invalid: {e}"))?;
    }
    if config.tenant_isolated && vault_encryption == "platform_sealed" {
        return Err(
            "cbpro.vault_encryption='platform_sealed' requires cbpro.tenant_isolated=false"
                .to_string(),
        );
    }
    if !config.tenant_isolated && vault_encryption == "tenant_sealed" {
        return Err(
            "cbpro.vault_encryption='tenant_sealed' requires cbpro.tenant_isolated=true"
                .to_string(),
        );
    }
    if vault_capture_mode == "audit_only"
        && !config.tenant_isolated
        && vault_encryption == "platform_sealed"
    {
        return Err(
            "cbpro.vault_capture_mode='audit_only' is incompatible with shared platform_sealed"
                .to_string(),
        );
    }
    Ok(())
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantAccessRequest {
    pub tenant_id: uuid::Uuid,
    #[serde(default)]
    pub config: Option<TenantProductConfig>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TenantProductDetail {
    pub id: Uuid,
    pub product_id: Uuid,
    pub product_code: String,
    pub product_name: String,
    pub description: Option<String>,
    pub timeout_secs: i32,
    pub enabled: bool,
    #[serde(default)]
    pub cb_pro_enabled: bool,
    #[serde(default = "default_cb_failure_threshold")]
    pub cb_failure_threshold: i32,
    #[serde(default = "default_cb_success_threshold")]
    pub cb_success_threshold: i32,
    #[serde(default = "default_cb_cooldown_secs")]
    pub cb_cooldown_secs: i32,
    pub unit_price: String,
    pub currency: String,
    #[serde(default)]
    pub cb_pro_fallback: bool,
    #[serde(default)]
    pub config: TenantProductConfig,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProductTenantAccess {
    pub id: Uuid,
    pub tenant_uuid: Uuid,
    pub tenant_code: String,
    pub tenant_id: String,
    pub tenant_name: String,
    pub tenant_enabled: bool,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProductIdReservation {
    pub id: Uuid,
    pub product_id: String,
    pub reserved_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthorizationDetail {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub tenant_code: String,
    pub tenant_name: String,
    pub product_id: Uuid,
    pub product_code: String,
    pub product_name: String,
    pub enabled: bool,
    #[serde(default)]
    pub cb_pro_enabled: bool,
    pub unit_price: String,
    pub currency: String,
    pub cb_pro_fallback: bool,
    #[serde(default)]
    pub config: TenantProductConfig,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[cfg(test)]
mod deny_unknown_tests {
    use super::{CBProPolicyConfig, TenantProductConfig};
    use serde_json::json;

    #[test]
    fn cbpro_latency_is_nested_object() {
        let cfg: CBProPolicyConfig = serde_json::from_value(json!({
            "latency": { "latency_simulation_enabled": true, "default_simulated_latency_ms": 50 }
        }))
        .expect("nested latency parses");
        assert!(cfg.latency.latency_simulation_enabled);
        assert_eq!(cfg.latency.default_simulated_latency_ms, 50);
        let value = serde_json::to_value(&cfg).expect("serialize");
        assert!(value.get("latency").is_some());
        assert!(value.get("latency_simulation_enabled").is_none());
    }

    #[test]
    fn cbpro_flat_latency_field_is_rejected() {
        let err = serde_json::from_value::<CBProPolicyConfig>(json!({
            "latency_simulation_enabled": true
        }))
        .expect_err("flat latency field must be rejected");
        assert!(err.to_string().contains("unknown field"));
    }

    #[test]
    fn tenant_product_config_rejects_unknown_field() {
        let err = serde_json::from_value::<TenantProductConfig>(json!({
            "unit_price": "0.001", "currency": "CNY", "cb_pro_fallback": false, "bogus": 1
        }))
        .expect_err("unknown field must be rejected");
        assert!(err.to_string().contains("unknown field"));
    }

    #[test]
    fn tenant_product_config_validates_unit_price_and_currency() {
        for valid_price in [
            "0",
            "0.000001",
            "0.001",
            "1.234567",
            "100000",
            "100000.000000",
        ] {
            let cfg = TenantProductConfig {
                unit_price: valid_price.to_string(),
                currency: "CNY".to_string(),
                ..TenantProductConfig::default()
            };
            assert!(
                cfg.validate().is_ok(),
                "expected valid unit_price '{valid_price}' to pass"
            );
        }

        for invalid_price in [
            "",
            " 0.001",
            "0.001 ",
            " 0.001 ",
            "-0.001",
            "-0",
            "+0.001",
            "0.0000001",
            "100000.000001",
            "100001",
            "1e-3",
            "NaN",
            "abc",
        ] {
            let cfg = TenantProductConfig {
                unit_price: invalid_price.to_string(),
                currency: "CNY".to_string(),
                ..TenantProductConfig::default()
            };
            assert!(
                cfg.validate().is_err(),
                "expected invalid unit_price '{invalid_price}' to be rejected"
            );
        }

        for bad_currency in ["", "USD", "cny", " CNY "] {
            let cfg = TenantProductConfig {
                unit_price: "0.001".to_string(),
                currency: bad_currency.to_string(),
                ..TenantProductConfig::default()
            };
            assert!(
                cfg.validate().is_err(),
                "expected invalid currency '{bad_currency}' to be rejected"
            );
        }
    }

    #[test]
    fn legacy_cbpro_json_deserializes_with_expected_defaults() {
        let legacy: CBProPolicyConfig = serde_json::from_value(json!({
            "mode": "cost_saving",
            "base_ttl_secs": 86400
        }))
        .expect("legacy json deserializes");
        assert_eq!(legacy.mode, "cost_saving");
        assert_eq!(legacy.base_ttl_secs, 86_400);
        assert_eq!(legacy.vault_capture_mode, "off");
        assert_eq!(legacy.vault_encryption, "tenant_sealed");
        assert!(legacy.tenant_isolated);
        assert_eq!(legacy.fingerprint_fields, Vec::<String>::new());
        assert!(legacy.cacheable_biz_rule.is_none());
        assert!(legacy.pdf_cache_url_jsonpath.is_none());
        assert_eq!(legacy.sim_delay_mode, "auto_quantile");
        assert!(super::validate_cbpro_policy_config(&legacy).is_ok());
    }

    #[test]
    fn validate_cbpro_policy_config_enforces_enums_ttls_paths_and_mutual_exclusions() {
        let mut cfg = CBProPolicyConfig {
            mode: "cost_saving".to_string(),
            base_ttl_secs: 0,
            ..CBProPolicyConfig::default()
        };
        assert!(super::validate_cbpro_policy_config(&cfg).is_ok());

        cfg.base_ttl_secs = 90 * 86_400 + 1;
        assert!(super::validate_cbpro_policy_config(&cfg).is_err());
        cfg.base_ttl_secs = 600;

        cfg.vault_capture_mode = "bogus".to_string();
        assert!(super::validate_cbpro_policy_config(&cfg).is_err());
        cfg.vault_capture_mode = "audit_and_cbpro".to_string();

        cfg.vault_encryption = "platform_sealed".to_string();
        assert!(
            super::validate_cbpro_policy_config(&cfg).is_err(),
            "tenant_isolated=true + platform_sealed must conflict"
        );
        cfg.tenant_isolated = false;
        assert!(super::validate_cbpro_policy_config(&cfg).is_ok());

        cfg.vault_encryption = "tenant_sealed".to_string();
        assert!(
            super::validate_cbpro_policy_config(&cfg).is_err(),
            "tenant_isolated=false + tenant_sealed must conflict"
        );
        cfg.vault_encryption = "platform_sealed".to_string();

        cfg.vault_capture_mode = "audit_only".to_string();
        assert!(
            super::validate_cbpro_policy_config(&cfg).is_err(),
            "audit_only + !tenant_isolated + platform_sealed must conflict"
        );
        cfg.vault_capture_mode = "audit_and_cbpro".to_string();

        cfg.fingerprint_fields = vec![
            "$.data.id".to_string(),
            "query:acct".to_string(),
            "header:X-Tenant".to_string(),
        ];
        assert!(super::validate_cbpro_policy_config(&cfg).is_ok());

        for bad_field in [
            "$",
            "$.",
            "$.a..b",
            "query:",
            "header:\n",
            "cookie:sid",
            "a.b",
        ] {
            cfg.fingerprint_fields = vec![bad_field.to_string()];
            assert!(
                super::validate_cbpro_policy_config(&cfg).is_err(),
                "expected invalid fingerprint_field: {bad_field:?}"
            );
        }
        cfg.fingerprint_fields = vec![];

        cfg.cacheable_biz_rule = Some(mazbri_core::channel_egress::BodyMatchRule {
            path: "$.code".to_string(),
            equals: vec![json!(0)],
        });
        assert!(super::validate_cbpro_policy_config(&cfg).is_ok());
        cfg.cacheable_biz_rule = Some(mazbri_core::channel_egress::BodyMatchRule {
            path: "$.code".to_string(),
            equals: vec![],
        });
        assert!(super::validate_cbpro_policy_config(&cfg).is_err());
        cfg.cacheable_biz_rule = None;

        cfg.pdf_cache_url_jsonpath = Some("$.data.pdf_url".to_string());
        assert!(super::validate_cbpro_policy_config(&cfg).is_ok());
        cfg.pdf_cache_url_jsonpath = Some("$".to_string());
        assert!(super::validate_cbpro_policy_config(&cfg).is_err());
        cfg.pdf_cache_url_jsonpath = None;

        cfg.sim_delay_mode = "manual_range".to_string();
        cfg.latency.default_simulated_latency_ms = 990;
        cfg.latency.latency_jitter_max_ms = 20;
        cfg.latency.max_simulated_delay_ms = 1_000;
        assert!(super::validate_cbpro_policy_config(&cfg).is_err());
        cfg.latency.max_simulated_delay_ms = 1_010;
        assert!(super::validate_cbpro_policy_config(&cfg).is_ok());
    }
}
