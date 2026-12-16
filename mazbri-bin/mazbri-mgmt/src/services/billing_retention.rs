//! 从配置中心（`cert-service /configs/mazbri-billing`）读取并缓存 `cleanup.usage_records_retention_days`，
//! 供 mgmt 侧所有 `usage_records` 明细读路径执行统一的保留期下界守卫。

use crate::handlers::CertServiceClientCfg;
use moka::future::Cache;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;
use tracing::warn;

/// `cert-service` 配置中心中计费服务的配置条目名。
pub const BILLING_CONFIG_SERVICE_NAME: &str = "mazbri-billing";
const CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, serde::Deserialize)]
struct PartialBillingToml {
    #[serde(default)]
    cleanup: Option<PartialCleanupToml>,
}

#[derive(Debug, serde::Deserialize)]
struct PartialCleanupToml {
    usage_records_retention_days: Option<i32>,
}

/// 从 `mazbri-billing.toml` 文本解析 `cleanup.usage_records_retention_days`（仅接受 `>= 1`）。
#[must_use]
pub fn parse_usage_records_retention_days(content: &str) -> Option<i32> {
    let parsed: PartialBillingToml = toml::from_str(content).ok()?;
    parsed
        .cleanup
        .and_then(|c| c.usage_records_retention_days)
        .filter(|&days| days >= 1)
}

/// 带 60s TTL 单飞缓存的计费明细保留天数读取器；同时同步更新共享原子值供 `BillingService` 复用。
pub struct BillingRetentionCache {
    cert_service: Arc<CertServiceClientCfg>,
    http_client: reqwest::Client,
    cache: Cache<(), i32>,
    shared_days: Arc<AtomicI32>,
}

impl BillingRetentionCache {
    #[must_use]
    pub fn new(cert_service: Arc<CertServiceClientCfg>, http_client: reqwest::Client) -> Self {
        let default_days = mazbri_billing::rollup::DEFAULT_USAGE_RECORDS_RETENTION_DAYS;
        Self {
            cert_service,
            http_client,
            cache: Cache::builder()
                .max_capacity(1)
                .time_to_live(CACHE_TTL)
                .build(),
            shared_days: Arc::new(AtomicI32::new(default_days)),
        }
    }

    /// 供 `BillingService` / `PgBillingRepository` 共享的实时保留天数原子引用。
    #[must_use]
    pub fn shared_days(&self) -> Arc<AtomicI32> {
        Arc::clone(&self.shared_days)
    }

    /// 读取当前生效的 `usage_records_retention_days`（60s 内命中缓存；拉取失败时回退上次成功值或默认 7 天）。
    pub async fn get(&self) -> i32 {
        let fallback = self.shared_days.load(Ordering::Relaxed).max(1);
        let url = format!(
            "{}/configs/{BILLING_CONFIG_SERVICE_NAME}",
            self.cert_service.url
        );
        let token = self.cert_service.token.clone();
        let client = self.http_client.clone();
        let shared = Arc::clone(&self.shared_days);

        self.cache
            .get_with((), async move {
                let days = match crate::audit::actor_header::send_to_cert(
                    client
                        .get(&url)
                        .bearer_auth(&token)
                        .timeout(Duration::from_secs(3)),
                )
                .await
                {
                    Ok(resp) if resp.status().is_success() => match resp.text().await {
                        Ok(body) => parse_usage_records_retention_days(&body).unwrap_or(
                            mazbri_billing::rollup::DEFAULT_USAGE_RECORDS_RETENTION_DAYS,
                        ),
                        Err(e) => {
                            warn!(error = %e, "读取 mazbri-billing 配置正文失败，沿用保留天数缓存");
                            fallback
                        }
                    },
                    Ok(resp) => {
                        warn!(
                            status = %resp.status(),
                            "拉取 mazbri-billing 配置返回非 2xx，沿用保留天数缓存"
                        );
                        fallback
                    }
                    Err(e) => {
                        warn!(error = %e, "拉取 mazbri-billing 配置失败，沿用保留天数缓存");
                        fallback
                    }
                };
                let normalized = days.max(1);
                shared.store(normalized, Ordering::Relaxed);
                normalized
            })
            .await
    }

    /// 当配置中心变更 `mazbri-billing` 配置时主动失效缓存。
    pub async fn invalidate(&self) {
        self.cache.invalidate(&()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::parse_usage_records_retention_days;

    #[test]
    fn parses_retention_days_from_billing_toml() {
        assert_eq!(
            parse_usage_records_retention_days(
                "[cleanup]\nenabled = true\nusage_records_retention_days = 14\n"
            ),
            Some(14)
        );
        assert_eq!(
            parse_usage_records_retention_days("[cleanup]\nusage_records_retention_days = 0\n"),
            None
        );
        assert_eq!(
            parse_usage_records_retention_days("[cleanup]\nenabled = true\n"),
            None
        );
        assert_eq!(
            parse_usage_records_retention_days("not valid = [toml"),
            None
        );
    }
}
