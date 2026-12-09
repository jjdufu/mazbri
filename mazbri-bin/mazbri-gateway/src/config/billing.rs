use serde::Deserialize;

/// `[billing]`：计费中间件总开关与用量上报。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillingMiddlewareConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub usage_record_enabled: bool,
    /// `[billing.balance_check]`
    #[serde(default)]
    pub balance_check: BalanceCheckConfig,
    /// `[billing.usage_events]`: L1 durable usage-event sink. `sink = "redpanda"` produces
    /// each billable usage event synchronously (acks=all) before the response is returned;
    /// on produce failure the request falls back to the outbox/deferred-retry path.
    #[serde(default)]
    pub usage_events: mazbri_billing::UsageEventsConfig,
}

/// `[billing.balance_check]`：余额预检。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BalanceCheckConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Hard cap for balance precheck (including L3 DB). Never block the proxy for tens of seconds.
    #[serde(default = "default_balance_check_timeout_ms")]
    pub timeout_ms: u64,
    /// On precheck timeout / pool / billing infra error: allow the request (true) or 503 (false).
    /// Insufficient balance still returns 402 either way.
    #[serde(default = "default_true")]
    pub fail_open: bool,
    /// `[billing.balance_check.cache]`
    #[serde(default)]
    pub cache: BalanceCacheConfig,
}

/// `[billing.balance_check.cache]`：余额预检 L1+L2 缓存（多副本时 L2=Redis 共享）。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BalanceCacheConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 低余额档 L1 本 Pod 内存 TTL（毫秒）
    #[serde(default = "default_balance_cache_l1_ttl_ms")]
    pub l1_ttl_ms: u64,
    /// 低余额档 L2 Redis TTL（秒，最小 1）
    #[serde(default = "default_balance_cache_l2_ttl_secs")]
    pub l2_ttl_secs: u64,
    /// 充裕余额判定阈值（整数元）
    #[serde(default = "default_high_balance_threshold_yuan")]
    pub high_balance_threshold_yuan: u64,
    /// 充裕余额档 L1 内存 TTL（秒）
    #[serde(default = "default_high_balance_l1_ttl_secs")]
    pub high_balance_l1_ttl_secs: u64,
    /// 充裕余额档 L2 Redis TTL（秒）
    #[serde(default = "default_high_balance_l2_ttl_secs")]
    pub high_balance_l2_ttl_secs: u64,
    /// 启动一次性有界预热最大账户数（0 关闭预热）
    #[serde(default = "default_balance_cache_warmup_limit")]
    pub warmup_limit: usize,
    /// 后台低频保活周期（秒）；0 = 关闭周期保活（仅保留启动预热 + `bal_inv` 预填）
    #[serde(default = "default_idle_refresh_interval_secs")]
    pub idle_refresh_interval_secs: u64,
}

impl BalanceCacheConfig {
    /// Validate tiered TTL and warmup bounds using same-unit checks.
    ///
    /// # Errors
    ///
    /// Returns an error when any TTL, threshold, or warmup bound violates startup invariants.
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.l1_ttl_ms < 500 {
            anyhow::bail!(
                "billing.balance_check.cache.l1_ttl_ms must be >= 500 (got {})",
                self.l1_ttl_ms
            );
        }
        if self.l2_ttl_secs < 1 {
            anyhow::bail!(
                "billing.balance_check.cache.l2_ttl_secs must be >= 1 (got {})",
                self.l2_ttl_secs
            );
        }
        if self.high_balance_threshold_yuan < 1 {
            anyhow::bail!(
                "billing.balance_check.cache.high_balance_threshold_yuan must be >= 1 (got {})",
                self.high_balance_threshold_yuan
            );
        }
        if self.high_balance_l1_ttl_secs.saturating_mul(1000) < self.l1_ttl_ms {
            anyhow::bail!(
                "billing.balance_check.cache.high_balance_l1_ttl_secs * 1000 ({}) must be >= l1_ttl_ms ({})",
                self.high_balance_l1_ttl_secs.saturating_mul(1000),
                self.l1_ttl_ms
            );
        }
        if self.high_balance_l1_ttl_secs > self.high_balance_l2_ttl_secs {
            anyhow::bail!(
                "billing.balance_check.cache.high_balance_l1_ttl_secs ({}) must be <= high_balance_l2_ttl_secs ({})",
                self.high_balance_l1_ttl_secs,
                self.high_balance_l2_ttl_secs
            );
        }
        if self.high_balance_l2_ttl_secs < self.l2_ttl_secs || self.high_balance_l2_ttl_secs > 600 {
            anyhow::bail!(
                "billing.balance_check.cache.high_balance_l2_ttl_secs ({}) must be within l2_ttl_secs ({})..=600",
                self.high_balance_l2_ttl_secs,
                self.l2_ttl_secs
            );
        }
        if self.warmup_limit > 50_000 {
            anyhow::bail!(
                "billing.balance_check.cache.warmup_limit ({}) must be <= 50000",
                self.warmup_limit
            );
        }
        if self.idle_refresh_interval_secs > 0 {
            if self.idle_refresh_interval_secs < 15 {
                anyhow::bail!(
                    "billing.balance_check.cache.idle_refresh_interval_secs ({}) must be 0 or >= 15",
                    self.idle_refresh_interval_secs
                );
            }
            if self.idle_refresh_interval_secs.saturating_add(15) > self.high_balance_l1_ttl_secs {
                anyhow::bail!(
                    "billing.balance_check.cache.idle_refresh_interval_secs + 15 ({}) must be <= high_balance_l1_ttl_secs ({})",
                    self.idle_refresh_interval_secs.saturating_add(15),
                    self.high_balance_l1_ttl_secs
                );
            }
        }
        Ok(())
    }
}

fn default_true() -> bool {
    true
}
fn default_balance_cache_l1_ttl_ms() -> u64 {
    // Recommended range 2000–10000 ms:
    // - lower → fresher balance, more L2/DB pressure
    // - higher → larger “stale allow” window after spend (fail-open still applies on infra errors)
    // Default 5s balances burst absorption vs overspend window for typical gateway QPS.
    5000
}
fn default_balance_cache_l2_ttl_secs() -> u64 {
    // Keep L2 ≥ L1; multi-replica sharing. Typical 5–15s.
    10
}
fn default_high_balance_threshold_yuan() -> u64 {
    500
}
fn default_high_balance_l1_ttl_secs() -> u64 {
    120
}
fn default_high_balance_l2_ttl_secs() -> u64 {
    600
}
fn default_balance_cache_warmup_limit() -> usize {
    5000
}
fn default_idle_refresh_interval_secs() -> u64 {
    45
}
fn default_balance_check_timeout_ms() -> u64 {
    500
}

impl Default for BillingMiddlewareConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            usage_record_enabled: true,
            balance_check: BalanceCheckConfig::default(),
            usage_events: mazbri_billing::UsageEventsConfig::default(),
        }
    }
}

impl Default for BalanceCheckConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            timeout_ms: default_balance_check_timeout_ms(),
            fail_open: true,
            cache: BalanceCacheConfig::default(),
        }
    }
}

impl Default for BalanceCacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            l1_ttl_ms: default_balance_cache_l1_ttl_ms(),
            l2_ttl_secs: default_balance_cache_l2_ttl_secs(),
            high_balance_threshold_yuan: default_high_balance_threshold_yuan(),
            high_balance_l1_ttl_secs: default_high_balance_l1_ttl_secs(),
            high_balance_l2_ttl_secs: default_high_balance_l2_ttl_secs(),
            warmup_limit: default_balance_cache_warmup_limit(),
            idle_refresh_interval_secs: default_idle_refresh_interval_secs(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_tables_parse_and_default() -> Result<(), toml::de::Error> {
        let cfg: BillingMiddlewareConfig = toml::from_str(
            "enabled = true\nusage_record_enabled = false\n\
             [balance_check]\nfail_open = false\n[balance_check.cache]\nl1_ttl_ms = 2000\n",
        )?;
        assert!(cfg.enabled);
        assert!(!cfg.usage_record_enabled);
        assert!(cfg.balance_check.enabled);
        assert!(!cfg.balance_check.fail_open);
        assert_eq!(cfg.balance_check.timeout_ms, 500);
        assert_eq!(cfg.balance_check.cache.l1_ttl_ms, 2000);
        assert_eq!(cfg.balance_check.cache.l2_ttl_secs, 10);
        assert_eq!(cfg.balance_check.cache.high_balance_threshold_yuan, 500);
        assert_eq!(cfg.balance_check.cache.high_balance_l1_ttl_secs, 120);
        assert_eq!(cfg.balance_check.cache.high_balance_l2_ttl_secs, 600);
        assert_eq!(cfg.balance_check.cache.warmup_limit, 5000);
        assert_eq!(cfg.balance_check.cache.idle_refresh_interval_secs, 45);
        cfg.balance_check.cache.validate().expect("defaults valid");
        Ok(())
    }

    #[test]
    fn idle_refresh_interval_validation_bounds() {
        let mut cfg = BalanceCacheConfig {
            idle_refresh_interval_secs: 0,
            ..BalanceCacheConfig::default()
        };
        cfg.validate().expect("0 disables idle refresh");

        cfg.idle_refresh_interval_secs = 14;
        assert!(cfg.validate().is_err(), "< 15 must be rejected");

        cfg.idle_refresh_interval_secs = 15;
        cfg.validate().expect("15 is valid when high_l1_ttl == 120");

        cfg.idle_refresh_interval_secs = 105;
        cfg.validate().expect("105 + 15 == 120 is valid");

        cfg.idle_refresh_interval_secs = 106;
        assert!(
            cfg.validate().is_err(),
            "106 + 15 > 120 must be rejected to prevent expiry window"
        );
    }

    #[test]
    fn legacy_flat_keys_and_unknown_cache_keys_rejected() {
        assert!(toml::from_str::<BillingMiddlewareConfig>("balance_check_enabled = true").is_err());
        assert!(
            toml::from_str::<BillingMiddlewareConfig>("[balance_check.cache]\nunknown_key = 123\n")
                .is_err()
        );
    }
}
