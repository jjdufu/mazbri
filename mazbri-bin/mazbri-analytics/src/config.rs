use anyhow::Result;
use mazbri_core::config::ValidateConfig;
use mazbri_core::{Identity, LogRouteConfig, TracingConfig};
use serde::Deserialize;
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnalyticsConfig {
    pub service_name: Identity,
    #[serde(default)]
    pub tracing: TracingConfig,
    #[serde(default)]
    pub log_routes: Vec<LogRouteConfig>,
    pub server: mazbri_core::ServerConfig,
    #[serde(default)]
    pub auth: AnalyticsAuthConfig,
    #[serde(default)]
    pub greptimedb: Option<GreptimeDBConfig>,
    pub clickhouse: ClickHouseConfig,
    pub admin: mazbri_admin::AdminConfig,
    #[serde(default)]
    pub metrics_targets: Vec<ServiceMetricTargetConfig>,
    #[serde(default)]
    pub admin_database: Option<mazbri_core::DatabaseConfig>,
    #[serde(default)]
    pub ssrf: mazbri_core::net::ssrf::SsrfConfig,
    #[serde(default)]
    pub alerting: Option<crate::alerting::AlertingConfig>,
    #[serde(default)]
    pub security: Option<crate::security::SecurityConfig>,
    #[serde(default)]
    pub anomaly: Option<crate::anomaly::AnomalyConfig>,
    #[serde(default)]
    pub slo: Option<crate::slo::SloConfig>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnalyticsAuthConfig {
    #[serde(default)]
    pub internal_token: String,
}

impl std::fmt::Debug for AnalyticsAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnalyticsAuthConfig")
            .field(
                "internal_token",
                &if self.internal_token.is_empty() {
                    ""
                } else {
                    "***"
                },
            )
            .finish()
    }
}

/// 非显式开发模式下内部鉴权令牌的最小长度。
pub const MIN_INTERNAL_TOKEN_LEN: usize = 32;

impl AnalyticsAuthConfig {
    /// # Errors
    ///
    /// 非开发模式下令牌为空、长度不足 32 字符或含空白字符时返回错误。
    pub fn validate(&self) -> Result<(), String> {
        self.validate_with_dev_mode(mazbri_core::is_dev_flag())
    }

    /// 供单测显式注入开发模式标志的内部校验入口。
    ///
    /// # Errors
    ///
    /// 当 `internal_token` 含空白字符，或非开发模式下为空/长度不足 [`MIN_INTERNAL_TOKEN_LEN`] 时返回错误。
    pub fn validate_with_dev_mode(&self, is_dev: bool) -> Result<(), String> {
        if self.internal_token.chars().any(char::is_whitespace) {
            return Err("auth.internal_token 不能包含空白字符".to_string());
        }
        if !is_dev {
            if self.internal_token.is_empty() {
                return Err(format!(
                    "非开发模式必须配置 auth.internal_token（至少 {MIN_INTERNAL_TOKEN_LEN} 字符）"
                ));
            }
            if self.internal_token.len() < MIN_INTERNAL_TOKEN_LEN {
                return Err(format!(
                    "auth.internal_token 长度不能少于 {MIN_INTERNAL_TOKEN_LEN} 字符（当前 {}）",
                    self.internal_token.len()
                ));
            }
        }
        Ok(())
    }
}
/// `request_logs` 明细表默认保留天数（与 `init-dbs` `request_logs_ttl_days` 对齐）。
pub const DEFAULT_REQUEST_LOGS_TTL_DAYS: u32 = 7;
/// `billing_charges` 实扣凭证表默认保留天数（与 `init-dbs` `billing_charges_ttl_days` 对齐）。
pub const DEFAULT_BILLING_CHARGES_TTL_DAYS: u32 = 7;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClickHouseConfig {
    #[serde(default = "default_clickhouse_database")]
    pub database: String,
    pub http_url: String,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default = "default_clickhouse_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_request_logs_ttl_days")]
    pub request_logs_ttl_days: u32,
    #[serde(default = "default_billing_charges_ttl_days")]
    pub billing_charges_ttl_days: u32,
}
fn default_clickhouse_database() -> String {
    "mazbri_logs".to_string()
}
fn default_clickhouse_timeout() -> u64 {
    30
}
fn default_request_logs_ttl_days() -> u32 {
    DEFAULT_REQUEST_LOGS_TTL_DAYS
}
fn default_billing_charges_ttl_days() -> u32 {
    DEFAULT_BILLING_CHARGES_TTL_DAYS
}
impl ClickHouseConfig {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn validate(&self) -> Result<(), String> {
        if self.http_url.is_empty() {
            return Err("clickhouse.http_url 是必需的".to_string());
        }
        if !self.http_url.starts_with("http://") && !self.http_url.starts_with("https://") {
            return Err(format!(
                "clickhouse.http_url must start with http:// or https://, got: {}",
                self.http_url
            ));
        }
        if self.database.is_empty() {
            return Err("clickhouse.database is required".to_string());
        }
        if self.timeout_secs == 0 {
            return Err("clickhouse.timeout_secs must be greater than 0".to_string());
        }
        if self.request_logs_ttl_days == 0 || self.request_logs_ttl_days > 365 {
            return Err("clickhouse.request_logs_ttl_days must be within 1..=365".to_string());
        }
        if self.billing_charges_ttl_days == 0 || self.billing_charges_ttl_days > 365 {
            return Err("clickhouse.billing_charges_ttl_days must be within 1..=365".to_string());
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GreptimeDBConfig {
    #[serde(default = "default_greptimedb_database")]
    pub database: String,
    pub http_url: String,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default = "default_greptimedb_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_greptimedb_compression")]
    pub compression: bool,
    #[serde(default = "default_greptimedb_query_timeout")]
    pub query_timeout_secs: u64,
    /// Docker Compose 项目隔离标签（cAdvisor `com.docker.compose.project`）。
    /// 默认 `"mazbri"`；显式配置为空字符串 `""` 时关闭项目过滤。
    #[serde(default = "default_container_compose_project")]
    pub container_compose_project: String,
    /// Kubernetes 命名空间隔离标签（cAdvisor `io.kubernetes.pod.namespace`）。
    #[serde(default)]
    pub container_k8s_namespace: Option<String>,
}
impl Default for GreptimeDBConfig {
    fn default() -> Self {
        Self {
            database: default_greptimedb_database(),
            http_url: String::new(),
            user: None,
            password: None,
            timeout_secs: default_greptimedb_timeout(),
            compression: default_greptimedb_compression(),
            query_timeout_secs: default_greptimedb_query_timeout(),
            container_compose_project: default_container_compose_project(),
            container_k8s_namespace: None,
        }
    }
}
fn default_greptimedb_database() -> String {
    "mazbri_logs".to_string()
}
fn default_greptimedb_timeout() -> u64 {
    30
}
fn default_greptimedb_compression() -> bool {
    true
}
fn default_greptimedb_query_timeout() -> u64 {
    30
}
fn default_container_compose_project() -> String {
    "mazbri".to_string()
}
fn is_valid_scope_label(value: &str) -> bool {
    value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}
impl GreptimeDBConfig {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn validate(&self) -> Result<(), String> {
        if self.http_url.is_empty() {
            return Err("greptimedb.http_url 是必需的".to_string());
        }
        if !self.http_url.starts_with("http://") && !self.http_url.starts_with("https://") {
            return Err(format!(
                "greptimedb.http_url must start with http:// or https://, got: {} / \
                 greptimedb.http_url 必须以 http:// 或 https:// 开头，实际值: {}",
                self.http_url, self.http_url
            ));
        }
        if self.database.is_empty() {
            return Err("greptimedb.database is required".to_string());
        }
        if self.timeout_secs == 0 {
            return Err("greptimedb.timeout_secs must be greater than 0".to_string());
        }
        if self.query_timeout_secs == 0 {
            return Err("greptimedb.query_timeout_secs must be greater than 0".to_string());
        }
        let project = self.container_compose_project.trim();
        if !project.is_empty() && !is_valid_scope_label(project) {
            return Err(format!(
                "greptimedb.container_compose_project 包含非法字符: {project}"
            ));
        }
        if let Some(ns) = self
            .container_k8s_namespace
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && !is_valid_scope_label(ns)
        {
            return Err(format!(
                "greptimedb.container_k8s_namespace 包含非法字符: {ns}"
            ));
        }
        if self.user.as_deref() == Some("default") && self.password.as_deref() == Some("") {
            tracing::warn!(
                "GreptimeDB is configured with default credentials (user='default', password=''). \
                 Consider using secure credentials in production! / \
                 GreptimeDB 配置了默认凭据（user='default', password=''）。\
                 生产环境请考虑使用安全的凭据！"
            );
        }
        Ok(())
    }
}
impl ValidateConfig for AnalyticsConfig {
    fn validate(&self) -> Result<()> {
        self.auth
            .validate()
            .map_err(|e| anyhow::anyhow!("鉴权配置无效: {e}"))?;
        if let Some(ref greptimedb) = self.greptimedb {
            greptimedb
                .validate()
                .map_err(|e| anyhow::anyhow!("GreptimeDB 配置无效: {e}"))?;
        }
        self.clickhouse
            .validate()
            .map_err(|e| anyhow::anyhow!("ClickHouse 配置无效: {e}"))?;
        if let Some(ref anomaly) = self.anomaly {
            anomaly
                .validate()
                .map_err(|e| anyhow::anyhow!("anomaly: {e}"))?;
        }
        if let Some(ref security) = self.security {
            security
                .validate()
                .map_err(|e| anyhow::anyhow!("security: {e}"))?;
        }
        if let Some(ref slo) = self.slo {
            slo.validate().map_err(|e| anyhow::anyhow!("slo: {e}"))?;
        }
        for target in &self.metrics_targets {
            if target.resolved_endpoints().is_empty() {
                anyhow::bail!(
                    "metrics_targets[{}] 至少需要配置一个 endpoints 地址",
                    target.key.as_str()
                );
            }
        }
        if let Some(ref alerting) = self.alerting {
            alerting
                .validate()
                .map_err(|e| anyhow::anyhow!("告警配置无效: {e}"))?;
            if alerting.enabled && self.admin_database.is_none() && alerting.database.is_none() {
                anyhow::bail!("启用告警时必须配置 [admin_database] 或 [alerting.database]");
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceMetricTargetConfig {
    /// 规范服务名，反序列化时即校验
    pub key: Identity,
    pub name: String,
    /// 多节点指标抓取地址列表（与 vector `prometheus_scrape` 目标一致）
    #[serde(default)]
    pub endpoints: Vec<String>,
}

impl ServiceMetricTargetConfig {
    #[must_use]
    pub fn resolved_endpoints(&self) -> Vec<String> {
        let mut out = Vec::new();
        for ep in &self.endpoints {
            let trimmed = ep.trim();
            if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
                out.push(trimmed.to_owned());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::{AnalyticsAuthConfig, MIN_INTERNAL_TOKEN_LEN, ServiceMetricTargetConfig};

    #[test]
    fn metric_target_config_uses_endpoints_list_only() {
        let parsed: ServiceMetricTargetConfig = toml::from_str(
            r#"
key = "mazbri-auth"
name = "认证服务"
endpoints = [" http://10.0.0.1:9000/metrics ", "", "http://10.0.0.1:9000/metrics", "http://10.0.0.2:9000/metrics"]
"#,
        )
        .expect("endpoints list should deserialize");
        assert_eq!(
            parsed.resolved_endpoints(),
            vec![
                "http://10.0.0.1:9000/metrics".to_string(),
                "http://10.0.0.2:9000/metrics".to_string(),
            ]
        );

        let legacy = toml::from_str::<ServiceMetricTargetConfig>(
            r#"
key = "mazbri-auth"
name = "认证服务"
endpoint = "http://10.0.0.1:9000/metrics"
"#,
        );
        assert!(
            legacy.is_err(),
            "legacy single-instance endpoint must be rejected"
        );
    }

    #[test]
    fn auth_config_enforces_token_length_and_no_whitespace_in_prod() {
        let empty = AnalyticsAuthConfig {
            internal_token: String::new(),
        };
        assert!(empty.validate_with_dev_mode(false).is_err());
        assert!(empty.validate_with_dev_mode(true).is_ok());

        let short = AnalyticsAuthConfig {
            internal_token: "a".repeat(MIN_INTERNAL_TOKEN_LEN - 1),
        };
        assert!(short.validate_with_dev_mode(false).is_err());
        assert!(short.validate_with_dev_mode(true).is_ok());

        let with_space = AnalyticsAuthConfig {
            internal_token: format!("{} {}", "a".repeat(20), "b".repeat(20)),
        };
        assert!(with_space.validate_with_dev_mode(false).is_err());
        assert!(with_space.validate_with_dev_mode(true).is_err());

        let valid = AnalyticsAuthConfig {
            internal_token: "a".repeat(MIN_INTERNAL_TOKEN_LEN),
        };
        assert!(valid.validate_with_dev_mode(false).is_ok());
        assert!(valid.validate_with_dev_mode(true).is_ok());
    }
}
