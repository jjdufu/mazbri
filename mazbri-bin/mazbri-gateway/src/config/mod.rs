mod billing;
mod callback;
mod channel_rate_limit;
mod cors;
mod route_reload;
mod tarpc;
mod types;
use anyhow::Result;
pub use billing::BillingMiddlewareConfig;
pub use callback::CallbackWorkerTomlConfig;
pub use channel_rate_limit::{ChannelRateLimitConfig, ChannelRateLimitMode};
pub use cors::CorsConfig;
use mazbri_core::TrustedProxyIpExtractor;
use mazbri_core::config::{ServiceConfig, ValidateConfig};
pub use route_reload::RouteReloadConfig;
use serde::Deserialize;
use std::fmt;
pub use tarpc::{CircuitBreakerCacheConfig, TarpcConfig};
pub use types::{BypassWarmupConfig, ServiceEndpoint, ServicesConfig};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct GatewayServerConfigRaw {
    pub host: String,
    pub port: u16,
    #[serde(default = "default_shutdown_timeout")]
    pub graceful_shutdown_timeout_secs: u64,
    #[serde(default = "default_max_server_connections")]
    pub max_connections: u32,
    #[serde(default = "default_true")]
    pub tcp_nodelay: bool,
    #[serde(default = "default_tcp_keepalive_secs")]
    pub tcp_keepalive_secs: u64,
    #[serde(default = "default_true")]
    pub http1_keep_alive: bool,
    #[serde(default = "default_http1_header_read_timeout_secs")]
    pub http1_header_read_timeout_secs: u64,
    #[serde(default = "default_true")]
    pub compression_enabled: bool,
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
}

fn default_shutdown_timeout() -> u64 {
    5
}
fn default_max_server_connections() -> u32 {
    10_000
}
fn default_true() -> bool {
    true
}
fn default_tcp_keepalive_secs() -> u64 {
    60
}
fn default_http1_header_read_timeout_secs() -> u64 {
    30
}

#[derive(Debug, Clone, Deserialize)]
#[serde(from = "GatewayServerConfigRaw")]
pub struct GatewayServerConfig {
    pub inner: mazbri_core::ServerConfig,
    pub trusted_proxies: Vec<String>,
}

impl From<GatewayServerConfigRaw> for GatewayServerConfig {
    fn from(raw: GatewayServerConfigRaw) -> Self {
        Self {
            inner: mazbri_core::ServerConfig {
                host: raw.host,
                port: raw.port,
                graceful_shutdown_timeout_secs: raw.graceful_shutdown_timeout_secs,
                max_connections: raw.max_connections,
                tcp_nodelay: raw.tcp_nodelay,
                tcp_keepalive_secs: raw.tcp_keepalive_secs,
                http1_keep_alive: raw.http1_keep_alive,
                http1_header_read_timeout_secs: raw.http1_header_read_timeout_secs,
                compression_enabled: raw.compression_enabled,
            },
            trusted_proxies: raw.trusted_proxies,
        }
    }
}

impl std::ops::Deref for GatewayServerConfig {
    type Target = mazbri_core::ServerConfig;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

pub const MIN_TOKEN_EXPIRATION_SECS: usize = 60;
pub const MAX_TOKEN_EXPIRATION_SECS: usize = 86_400;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    #[serde(default = "default_token_expiration")]
    pub token_expiration_secs: usize,
    #[serde(default = "default_jwt_kid")]
    pub jwt_kid: String,
    #[serde(default = "default_token_rate_limit_qps")]
    pub token_rate_limit_qps: u64,
    #[serde(default = "default_token_rate_limit_burst")]
    pub token_rate_limit_burst: u64,
}
fn default_token_expiration() -> usize {
    1800
}
fn default_jwt_kid() -> String {
    "hs256-v1".to_string()
}
fn default_token_rate_limit_qps() -> u64 {
    0
}
fn default_token_rate_limit_burst() -> u64 {
    0
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    pub server: GatewayServerConfig,
    pub database: mazbri_core::DatabaseConfig,
    pub services: ServicesConfig,
    pub redis: mazbri_core::redis::RedisConfig,
    pub auth: AuthConfig,
    #[serde(default)]
    pub cors: CorsConfig,
    pub billing_database: Option<mazbri_core::DatabaseConfig>,
    /// Cache DB (`mazbri_cache`) directly driving per-tenant response cache policy (`cache_configs`)
    /// lookup. Same shape as cache-service `[database]`. When absent, response caching stays
    /// disabled and the gateway skips cache RPC.
    #[serde(default)]
    pub cache_database: Option<mazbri_core::DatabaseConfig>,
    #[serde(default)]
    pub billing: BillingMiddlewareConfig,
    #[serde(default)]
    pub admin: mazbri_admin::AdminConfig,
    #[serde(default)]
    pub tarpc: TarpcConfig,
    #[serde(default)]
    pub circuit_breaker: CircuitBreakerCacheConfig,
    /// 路由热加载（默认 interval=5s）。
    #[serde(default)]
    pub route_reload: RouteReloadConfig,
    /// 产品详情缓存：数据库通知叫醒，轮询保底。
    #[serde(default)]
    pub config_watch: mazbri_core::config_watch::ConfigWatchConfig,
    /// 租户产品详情缓存（容量与基础 TTL，支持通过 `[product_cache]` 覆盖）。
    #[serde(default)]
    pub product_cache: mazbri_product::ProductConfig,
    /// 通道总限流（`channels.qps_limit`，跨租户；与租户限流无关）。
    #[serde(default)]
    pub channel_rate_limit: ChannelRateLimitConfig,
    /// Tenant callback delivery fleet (multi-worker + bounded concurrent HTTP).
    #[serde(default)]
    pub callback: CallbackWorkerTomlConfig,
    /// Outbound SSRF policy applied to tenant callback deliveries.
    #[serde(default)]
    pub ssrf: mazbri_core::net::ssrf::SsrfConfig,
    /// 启动期与周期性 bypass 渠道预热配置（`[bypass_warmup]`）。
    #[serde(default)]
    pub bypass_warmup: BypassWarmupConfig,
    /// Controlled PDF download shortlink signing and concurrency configuration (`[payload_files]`).
    #[serde(default)]
    pub payload_files: Option<PayloadFilesConfig>,
    /// `RustFS` S3-compatible object storage configuration (`[payload_vault]`).
    #[serde(default)]
    pub payload_vault: Option<mazbri_payload_vault::VaultConfig>,
    /// Bounded Redpanda payload archive producer configuration (`[payload_archive]`).
    #[serde(default)]
    pub payload_archive: Option<GatewayArchiveConfig>,
}

const fn default_max_pdf_concurrency() -> usize {
    8
}
const fn default_pdf_token_ttl_secs() -> u64 {
    1_800
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PayloadFilesConfig {
    pub public_base_url: String,
    pub file_token_secret: String,
    #[serde(default)]
    pub previous_file_token_secret: Option<String>,
    #[serde(default = "default_max_pdf_concurrency")]
    pub max_concurrent_pdf_downloads: usize,
    #[serde(default = "default_pdf_token_ttl_secs")]
    pub token_ttl_secs: u64,
}

impl fmt::Debug for PayloadFilesConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PayloadFilesConfig")
            .field("public_base_url", &self.public_base_url)
            .field("file_token_secret", &"***")
            .field(
                "previous_file_token_secret",
                &self.previous_file_token_secret.as_ref().map(|_| "***"),
            )
            .field(
                "max_concurrent_pdf_downloads",
                &self.max_concurrent_pdf_downloads,
            )
            .field("token_ttl_secs", &self.token_ttl_secs)
            .finish()
    }
}

impl PayloadFilesConfig {
    /// # Errors
    ///
    /// Returns an error if `public_base_url`, `file_token_secret`, concurrency, or TTL constraints fail.
    pub fn validate(&self) -> Result<()> {
        let parsed = reqwest::Url::parse(self.public_base_url.trim())
            .map_err(|e| anyhow::anyhow!("payload_files.public_base_url invalid URL: {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            anyhow::bail!("payload_files.public_base_url must use http or https scheme");
        }
        if parsed.host_str().is_none_or(str::is_empty) {
            anyhow::bail!("payload_files.public_base_url must contain a host");
        }
        if self.file_token_secret.len() < 32 {
            anyhow::bail!("payload_files.file_token_secret must be at least 32 bytes");
        }
        if self.max_concurrent_pdf_downloads < 1 {
            anyhow::bail!("payload_files.max_concurrent_pdf_downloads must be >= 1");
        }
        if !(60..=3_600).contains(&self.token_ttl_secs) {
            anyhow::bail!("payload_files.token_ttl_secs must be between 60 and 3600");
        }
        Ok(())
    }
}

fn default_archive_topic() -> String {
    "mazbri-payload-archive".to_string()
}
const fn default_archive_partitions() -> i32 {
    6
}
const fn default_archive_max_queue_items() -> usize {
    4_096
}
const fn default_archive_max_queue_bytes() -> usize {
    128 * 1024 * 1024
}
const fn default_archive_batch_max_items() -> usize {
    64
}
const fn default_archive_batch_max_bytes() -> usize {
    2 * 1024 * 1024
}
const fn default_archive_linger_ms() -> u64 {
    50
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayArchiveConfig {
    #[serde(default)]
    pub brokers: Vec<String>,
    #[serde(default = "default_archive_topic")]
    pub topic: String,
    #[serde(default = "default_archive_partitions")]
    pub partitions: i32,
    #[serde(default)]
    pub sasl_mechanism: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default = "default_archive_max_queue_items")]
    pub max_queue_items: usize,
    #[serde(default = "default_archive_max_queue_bytes")]
    pub max_queue_bytes: usize,
    #[serde(default = "default_archive_batch_max_items")]
    pub batch_max_items: usize,
    #[serde(default = "default_archive_batch_max_bytes")]
    pub batch_max_bytes: usize,
    #[serde(default = "default_archive_linger_ms")]
    pub linger_ms: u64,
}

impl fmt::Debug for GatewayArchiveConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatewayArchiveConfig")
            .field("brokers", &self.brokers)
            .field("topic", &self.topic)
            .field("partitions", &self.partitions)
            .field("sasl_mechanism", &self.sasl_mechanism)
            .field("username", &self.username)
            .field("password", &"***")
            .field("max_queue_items", &self.max_queue_items)
            .field("max_queue_bytes", &self.max_queue_bytes)
            .field("batch_max_items", &self.batch_max_items)
            .field("batch_max_bytes", &self.batch_max_bytes)
            .field("linger_ms", &self.linger_ms)
            .finish()
    }
}

impl GatewayArchiveConfig {
    /// # Errors
    ///
    /// Returns an error if broker, topic, partition, queue, or batch bounds are invalid.
    pub fn validate(&self) -> Result<()> {
        if self.brokers.is_empty() {
            anyhow::bail!("payload_archive.brokers must not be empty");
        }
        if self.topic.trim().is_empty() {
            anyhow::bail!("payload_archive.topic must not be empty");
        }
        if self.partitions < 1 {
            anyhow::bail!("payload_archive.partitions must be >= 1");
        }
        if self.max_queue_items < 1 {
            anyhow::bail!("payload_archive.max_queue_items must be >= 1");
        }
        if self.max_queue_bytes < 1024 {
            anyhow::bail!("payload_archive.max_queue_bytes must be >= 1024");
        }
        if self.batch_max_items < 1 {
            anyhow::bail!("payload_archive.batch_max_items must be >= 1");
        }
        if self.batch_max_bytes < 1024 {
            anyhow::bail!("payload_archive.batch_max_bytes must be >= 1024");
        }
        if self.linger_ms < 1 {
            anyhow::bail!("payload_archive.linger_ms must be >= 1");
        }
        Ok(())
    }
}
impl ServiceConfig for GatewayConfig {
    fn admin_health(&self) -> Option<mazbri_core::config::AdminHealthEndpoint<'_>> {
        self.admin
            .enabled
            .then(|| mazbri_core::config::AdminHealthEndpoint {
                port: self.admin.port,
                path: &self.admin.health_path,
            })
    }
    fn server_config(&self) -> &mazbri_core::ServerConfig {
        &self.server.inner
    }
}
impl ValidateConfig for GatewayConfig {
    fn validate(&self) -> Result<()> {
        let service_urls: [(&str, &str); 4] = [
            ("services.auth", &self.services.auth.url),
            ("services.ratelimit", &self.services.ratelimit.url),
            ("services.cache", &self.services.cache.url),
            ("services.billing", &self.services.billing.url),
        ];
        for (field_name, url) in &service_urls {
            if url.is_empty() {
                anyhow::bail!(
                    "{field_name} is required and must not be empty\n\
                     {field_name} 是必填项，不能为空"
                );
            }
            if !url.contains(':') {
                anyhow::bail!(
                    "{field_name} must be in host:port format\n\
                     {field_name} 格式必须为 host:port"
                );
            }
        }
        if let Some(ref cbpro_ext_url) = self.services.cbpro_ext {
            if cbpro_ext_url.url.is_empty() {
                anyhow::bail!(
                    "services.cbpro_ext is required and must not be empty\n\
                     services.cbpro_ext 是必填项，不能为空"
                );
            }
            if !cbpro_ext_url.url.contains(':') {
                anyhow::bail!(
                    "services.cbpro_ext must be in host:port format\n\
                     services.cbpro_ext 格式必须为 host:port"
                );
            }
        }
        self.cors.validate()?;
        self.redis.validate()?;
        self.route_reload.validate()?;
        self.config_watch.validate()?;
        if self.product_cache.cache_size == 0 || self.product_cache.cache_ttl_secs == 0 {
            anyhow::bail!(
                "product_cache.cache_size and product_cache.cache_ttl_secs must be at least 1"
            );
        }
        if self
            .product_cache
            .stale_grace_secs
            .is_some_and(|secs| secs > 60)
        {
            anyhow::bail!("product_cache.stale_grace_secs must not exceed 60");
        }
        if self.product_cache.lookup_wait_budget_ms == Some(0) {
            anyhow::bail!("product_cache.lookup_wait_budget_ms must be at least 1");
        }
        self.channel_rate_limit.validate()?;
        self.billing.balance_check.cache.validate()?;
        TrustedProxyIpExtractor::parse(&self.server.trusted_proxies)
            .map_err(|err| anyhow::anyhow!("server.trusted_proxies invalid: {err}"))?;
        if !(MIN_TOKEN_EXPIRATION_SECS..=MAX_TOKEN_EXPIRATION_SECS)
            .contains(&self.auth.token_expiration_secs)
        {
            anyhow::bail!(
                "auth.token_expiration_secs must be between {MIN_TOKEN_EXPIRATION_SECS} and {MAX_TOKEN_EXPIRATION_SECS}"
            );
        }
        if self.auth.jwt_kid.trim().is_empty() {
            anyhow::bail!("auth.jwt_kid must not be empty");
        }
        validate_database_config("database", &self.database)?;
        if self.billing.enabled
            && let Some(ref billing_db) = self.billing_database
        {
            validate_database_config("billing_database", billing_db)?;
        }
        if let Some(ref cache_db) = self.cache_database {
            validate_database_config("cache_database", cache_db)?;
        }
        if let Some(ref files) = self.payload_files {
            files.validate()?;
        }
        if let Some(ref vault) = self.payload_vault {
            ValidateConfig::validate(vault)?;
        }
        if let Some(ref archive) = self.payload_archive {
            archive.validate()?;
        }
        Ok(())
    }
}

fn validate_database_config(section: &str, cfg: &mazbri_core::DatabaseConfig) -> Result<()> {
    if cfg.host.as_deref().map(str::trim).is_none_or(str::is_empty) {
        anyhow::bail!("{section}.host is required and must not be empty");
    }
    if cfg.name.as_deref().map(str::trim).is_none_or(str::is_empty) {
        anyhow::bail!("{section}.name is required and must not be empty");
    }
    let has_direct_creds = cfg
        .username
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
        && cfg.password.as_deref().is_some_and(|p| !p.is_empty());
    let has_creds_file = cfg
        .credentials_file
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if !has_direct_creds && !has_creds_file {
        anyhow::bail!(
            "{section} must specify non-empty username+password or a non-empty credentials_file"
        );
    }
    if cfg.max_connections == 0 {
        anyhow::bail!("{section}.max_connections must be at least 1");
    }
    if cfg.min_connections > cfg.max_connections {
        anyhow::bail!(
            "{section}.min_connections ({}) must not exceed max_connections ({})",
            cfg.min_connections,
            cfg.max_connections
        );
    }
    if cfg.acquire_timeout_ms == Some(0) {
        anyhow::bail!("{section}.acquire_timeout_ms must be at least 1");
    }
    if cfg.acquire_timeout_secs == Some(0) {
        anyhow::bail!("{section}.acquire_timeout_secs must be at least 1");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_gateway_toml(extra: &str) -> String {
        format!(
            r#"
[server]
host = "0.0.0.0"
port = 8888

[database]
host = "main.pgsql.local"
name = "mazbri_platform"
username = "mazbri_platform"
password = "secret"

[services]
auth_url = "mazbri-auth:8888"
ratelimit_url = "mazbri-ratelimit:8888"
cache_url = "mazbri-cache:8888"
billing_url = "mazbri-billing:8888"
cbpro_url = "mazbri-cbpro:8888"
bypass_url = "mazbri-bypass:8888"

[redis]
url = "redis://127.0.0.1:6379/0"

[auth]
token_expiration_secs = 1800

{extra}
"#
        )
    }

    #[test]
    fn t2_2_database_pool_validation_rules() {
        let valid: GatewayConfig =
            toml::from_str(&minimal_gateway_toml("")).expect("parse valid config");
        valid.validate().expect("valid config must pass");

        // credentials_file mode passes.
        let creds_file_cfg: GatewayConfig = toml::from_str(&minimal_gateway_toml(
            r#"
[cache_database]
host = "main.pgsql.local"
name = "mazbri_cache"
credentials_file = "/run/secrets/db.creds"
min_connections = 2
max_connections = 8
acquire_timeout_ms = 500
"#,
        ))
        .expect("parse creds_file");
        creds_file_cfg
            .validate()
            .expect("credentials_file config must pass");

        // billing.enabled = false does not fail on invalid billing_database.
        let billing_off: GatewayConfig = toml::from_str(&minimal_gateway_toml(
            r#"
[billing]
enabled = false

[billing_database]
host = ""
name = ""
"#,
        ))
        .expect("parse billing off");
        billing_off
            .validate()
            .expect("disabled billing must not block startup");

        // Missing host, name, creds, blank username, min > max, max = 0, zero timeouts all fail.
        for bad_section in [
            "[cache_database]\nhost = \" \"\nname = \"c\"\nusername = \"u\"\npassword = \"p\"",
            "[cache_database]\nhost = \"h\"\nname = \"\"\nusername = \"u\"\npassword = \"p\"",
            "[cache_database]\nhost = \"h\"\nname = \"c\"\nusername = \"   \"\npassword = \"p\"",
            "[cache_database]\nhost = \"h\"\nname = \"c\"\nusername = \"u\"\npassword = \"\"",
            "[cache_database]\nhost = \"h\"\nname = \"c\"\nusername = \"u\"\npassword = \"p\"\nmin_connections = 5\nmax_connections = 2",
            "[cache_database]\nhost = \"h\"\nname = \"c\"\nusername = \"u\"\npassword = \"p\"\nmin_connections = 0\nmax_connections = 0",
            "[cache_database]\nhost = \"h\"\nname = \"c\"\nusername = \"u\"\npassword = \"p\"\nacquire_timeout_ms = 0",
            "[cache_database]\nhost = \"h\"\nname = \"c\"\nusername = \"u\"\npassword = \"p\"\nacquire_timeout_secs = 0",
        ] {
            let cfg: GatewayConfig =
                toml::from_str(&minimal_gateway_toml(bad_section)).expect("parse bad section");
            assert!(
                cfg.validate().is_err(),
                "expected validation failure for:\n{bad_section}"
            );
        }
    }

    #[test]
    fn t3_5_product_cache_swr_config_validation() {
        let ok_cfg: GatewayConfig = toml::from_str(&minimal_gateway_toml(
            "\n[product_cache]\nstale_grace_secs = 60\nlookup_wait_budget_ms = 400\n",
        ))
        .expect("parse valid product_cache");
        ok_cfg.validate().expect("valid product_cache must pass");

        let too_large_grace: GatewayConfig = toml::from_str(&minimal_gateway_toml(
            "\n[product_cache]\nstale_grace_secs = 61\n",
        ))
        .expect("parse grace > 60");
        assert!(too_large_grace.validate().is_err());

        let zero_budget: GatewayConfig = toml::from_str(&minimal_gateway_toml(
            "\n[product_cache]\nlookup_wait_budget_ms = 0\n",
        ))
        .expect("parse budget = 0");
        assert!(zero_budget.validate().is_err());
    }

    #[test]
    fn t4_3_default_graceful_shutdown_timeout_is_5_secs() {
        let cfg: GatewayConfig =
            toml::from_str(&minimal_gateway_toml("")).expect("parse minimal config");
        assert_eq!(cfg.server.graceful_shutdown_timeout_secs, 5);
    }

    #[test]
    fn balance_cache_tiered_ttl_and_warmup_validation_rules() {
        let default_cfg: GatewayConfig =
            toml::from_str(&minimal_gateway_toml("")).expect("parse default config");
        default_cfg.validate().expect("default TOML must pass");

        let valid_custom: GatewayConfig = toml::from_str(&minimal_gateway_toml(
            r"
[billing.balance_check.cache]
enabled = true
l1_ttl_ms = 500
l2_ttl_secs = 1
high_balance_threshold_yuan = 1
high_balance_l1_ttl_secs = 1
high_balance_l2_ttl_secs = 600
warmup_limit = 50000
idle_refresh_interval_secs = 0
",
        ))
        .expect("parse valid boundary config");
        valid_custom.validate().expect("boundary values must pass");

        for bad_cache_toml in [
            "[billing.balance_check.cache]\nl1_ttl_ms = 499\n",
            "[billing.balance_check.cache]\nl2_ttl_secs = 0\n",
            "[billing.balance_check.cache]\nhigh_balance_threshold_yuan = 0\n",
            "[billing.balance_check.cache]\nl1_ttl_ms = 5000\nhigh_balance_l1_ttl_secs = 4\n",
            "[billing.balance_check.cache]\nhigh_balance_l1_ttl_secs = 60\nhigh_balance_l2_ttl_secs = 50\n",
            "[billing.balance_check.cache]\nl2_ttl_secs = 30\nhigh_balance_l1_ttl_secs = 20\nhigh_balance_l2_ttl_secs = 25\n",
            "[billing.balance_check.cache]\nhigh_balance_l2_ttl_secs = 601\n",
            "[billing.balance_check.cache]\nwarmup_limit = 50001\n",
            "[billing.balance_check.cache]\nidle_refresh_interval_secs = 14\n",
            "[billing.balance_check.cache]\nhigh_balance_l1_ttl_secs = 50\nidle_refresh_interval_secs = 40\n",
        ] {
            let cfg: GatewayConfig =
                toml::from_str(&minimal_gateway_toml(bad_cache_toml)).expect("parse bad cache");
            assert!(
                cfg.validate().is_err(),
                "expected validation failure for:\n{bad_cache_toml}"
            );
        }

        assert!(
            toml::from_str::<GatewayConfig>(&minimal_gateway_toml(
                "[billing.balance_check.cache]\nunexpected_field = true\n"
            ))
            .is_err(),
            "unknown balance_check.cache field must be rejected by deny_unknown_fields"
        );
    }

    #[test]
    fn payload_vault_files_archive_config_redacts_secrets_and_validates() {
        let cfg: GatewayConfig = toml::from_str(&minimal_gateway_toml(
            r#"
[payload_files]
public_base_url = "https://gw.example.com"
file_token_secret = "0123456789abcdef0123456789abcdef"
previous_file_token_secret = "fedcba9876543210fedcba9876543210"
max_concurrent_pdf_downloads = 8
token_ttl_secs = 1800

[payload_vault]
endpoint = "http://rustfs.mazbri.local:19000"
region = "us-east-1"
bucket = "mazbri-vault"
access_key = "ak"
secret_key = "super-secret-s3-key"

[payload_archive]
brokers = ["redpanda.mazbri.local:9092"]
topic = "mazbri-payload-archive"
password = "super-secret-kafka-pw"
"#,
        ))
        .expect("parse payload configs");
        cfg.validate().expect("valid payload configs must pass");

        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("0123456789abcdef0123456789abcdef"));
        assert!(!dbg.contains("fedcba9876543210fedcba9876543210"));
        assert!(!dbg.contains("super-secret-s3-key"));
        assert!(!dbg.contains("super-secret-kafka-pw"));
        assert!(dbg.contains("***"));

        for bad in [
            "[payload_files]\npublic_base_url = \"ftp://gw.example.com\"\nfile_token_secret = \"0123456789abcdef0123456789abcdef\"",
            "[payload_files]\npublic_base_url = \"https://gw.example.com\"\nfile_token_secret = \"too-short\"",
            "[payload_files]\npublic_base_url = \"https://gw.example.com\"\nfile_token_secret = \"0123456789abcdef0123456789abcdef\"\nmax_concurrent_pdf_downloads = 0",
            "[payload_files]\npublic_base_url = \"https://gw.example.com\"\nfile_token_secret = \"0123456789abcdef0123456789abcdef\"\ntoken_ttl_secs = 59",
            "[payload_files]\npublic_base_url = \"https://gw.example.com\"\nfile_token_secret = \"0123456789abcdef0123456789abcdef\"\ntoken_ttl_secs = 3601",
        ] {
            let bad_cfg: GatewayConfig =
                toml::from_str(&minimal_gateway_toml(bad)).expect("parse bad payload_files");
            assert!(bad_cfg.validate().is_err(), "expected error for:\n{bad}");
        }
    }
}
