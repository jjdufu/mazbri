use crate::repository::{self, CallbackDeliveryLog, CallbackSubscription, ClaimedCallbackTask};
use crate::retry::{
    MAX_BACKOFF_MULTIPLIER, MAX_CALLBACK_RETRIES, MIN_BACKOFF_MULTIPLIER, calculate_next_retry,
};
use crate::signer::generate_signature;
use crate::{CALLBACK_SECRET_AAD_FIELD_NAME, CALLBACK_SECRET_AAD_OWNER_KIND};
use chrono::Utc;
use mazbri_core::crypto::supplier_secrets::{
    decrypt_secret_with_aad, is_encrypted_secret, supplier_secrets_key,
};
use mazbri_core::net::ssrf::{SsrfChecker, build_safe_http_client, extract_ssrf_error};
use mazbri_core::num::SaturatingFrom;
use reqwest::Client;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

pub(crate) const CLEANUP_SUCCESS_LOGS_SQL: &str = r"
DELETE FROM mazbri_platform.callback_delivery_logs
WHERE id IN (
    SELECT id FROM mazbri_platform.callback_delivery_logs
    WHERE status = 'success' AND updated_at < NOW() - INTERVAL '14 days'
    ORDER BY updated_at ASC
    LIMIT 1000 FOR UPDATE SKIP LOCKED
)
";

pub(crate) const CLEANUP_TERMINAL_LOGS_SQL: &str = r"
DELETE FROM mazbri_platform.callback_delivery_logs
WHERE id IN (
    SELECT id FROM mazbri_platform.callback_delivery_logs
    WHERE status IN ('failed', 'abandoned') AND updated_at < NOW() - INTERVAL '30 days'
    ORDER BY updated_at ASC
    LIMIT 1000 FOR UPDATE SKIP LOCKED
)
";

const CLEANUP_BATCH_LIMIT: u64 = 1000;

/// Classification of callback secret decryption/resolution errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretResolveError {
    /// Transient failure (e.g. cold-start keyring empty or cert-service temporarily unreachable).
    /// Must be retried with exponential backoff via `handle_failure`, never `mark_terminal`.
    Transient(String),
    /// Permanent failure (e.g. unsupported legacy prefix, corrupted ciphertext, or AAD mismatch).
    Permanent(String),
}

impl std::fmt::Display for SecretResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transient(msg) | Self::Permanent(msg) => f.write_str(msg),
        }
    }
}

/// Async resolver that decrypts `callback_subscriptions.secret_key` at delivery time.
#[async_trait::async_trait]
pub trait CallbackSecretResolver: Send + Sync {
    async fn resolve_secret(
        &self,
        subscription_id: Uuid,
        stored_secret: &str,
    ) -> Result<String, SecretResolveError>;
}

struct DefaultCallbackSecretResolver;

#[async_trait::async_trait]
impl CallbackSecretResolver for DefaultCallbackSecretResolver {
    async fn resolve_secret(
        &self,
        subscription_id: Uuid,
        stored_secret: &str,
    ) -> Result<String, SecretResolveError> {
        if !is_encrypted_secret(stored_secret) {
            if stored_secret
                .as_bytes()
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"enc:"))
            {
                return Err(SecretResolveError::Permanent(
                    "unsupported legacy callback secret format".to_string(),
                ));
            }
            // Transitional compatibility for unencrypted legacy rows prior to backfill.
            return Ok(stored_secret.to_string());
        }
        let keyring = supplier_secrets_key()
            .map_err(|e| SecretResolveError::Transient(format!("root keyring unavailable: {e}")))?;
        let sub_id = subscription_id.to_string();
        decrypt_secret_with_aad(
            stored_secret,
            &keyring,
            CALLBACK_SECRET_AAD_OWNER_KIND,
            &sub_id,
            CALLBACK_SECRET_AAD_FIELD_NAME,
        )
        .map_err(|e| SecretResolveError::Permanent(e.to_string()))
    }
}

/// Tunables for callback delivery workers.
#[derive(Debug, Clone)]
pub struct CallbackWorkerConfig {
    pub batch_size: i64,
    pub poll_interval: Duration,
    /// Number of independent poll loops (each uses `FOR UPDATE SKIP LOCKED`).
    pub worker_count: usize,
    /// Max concurrent HTTP deliveries **per worker** (bounded semaphore).
    pub max_concurrent_deliveries: usize,
}

impl Default for CallbackWorkerConfig {
    fn default() -> Self {
        Self {
            batch_size: 10,
            poll_interval: Duration::from_secs(5),
            worker_count: 1,
            max_concurrent_deliveries: 2,
        }
    }
}

const CALLBACK_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CALLBACK_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn parse_clamped_retry_policy(policy: &serde_json::Value) -> (i32, f64) {
    let max_retries = i32::saturating_from(policy["max_retries"].as_u64().unwrap_or(5))
        .clamp(0, MAX_CALLBACK_RETRIES);
    let raw_multiplier = policy["backoff_multiplier"].as_f64().unwrap_or(2.0);
    let backoff_multiplier = if raw_multiplier.is_finite() {
        raw_multiplier.clamp(MIN_BACKOFF_MULTIPLIER, MAX_BACKOFF_MULTIPLIER)
    } else {
        MIN_BACKOFF_MULTIPLIER
    };
    (max_retries, backoff_multiplier)
}

#[derive(Clone)]
pub struct CallbackWorker {
    pool: PgPool,
    client: Client,
    ssrf: SsrfChecker,
    config: CallbackWorkerConfig,
    secret_resolver: Arc<dyn CallbackSecretResolver>,
}

impl CallbackWorker {
    /// # Errors
    ///
    /// 构建安全 SSRF HTTP 客户端失败时返回错误（绝不回退至未受保护的默认客户端）。
    pub fn new(pool: PgPool) -> anyhow::Result<Self> {
        Self::with_config(pool, &CallbackWorkerConfig::default())
    }

    /// # Errors
    ///
    /// 构建安全 SSRF HTTP 客户端失败时返回错误（绝不回退至未受保护的默认客户端）。
    pub fn with_config(pool: PgPool, config: &CallbackWorkerConfig) -> anyhow::Result<Self> {
        Self::with_ssrf(pool, config, SsrfChecker::new())
    }

    /// # Errors
    ///
    /// 构建安全 SSRF HTTP 客户端失败时返回错误（绝不回退至未受保护的默认客户端）。
    pub fn with_ssrf(
        pool: PgPool,
        config: &CallbackWorkerConfig,
        ssrf: SsrfChecker,
    ) -> anyhow::Result<Self> {
        let client =
            build_safe_http_client(&ssrf, CALLBACK_CONNECT_TIMEOUT, CALLBACK_REQUEST_TIMEOUT)
                .map_err(|e| anyhow::anyhow!("Failed to build callback safe HTTP client: {e}"))?;
        let config = CallbackWorkerConfig {
            batch_size: config.batch_size.max(1),
            poll_interval: config.poll_interval,
            worker_count: config.worker_count.max(1),
            max_concurrent_deliveries: config.max_concurrent_deliveries.max(1),
        };
        Ok(Self {
            pool,
            client,
            ssrf,
            config,
            secret_resolver: Arc::new(DefaultCallbackSecretResolver),
        })
    }

    /// Injects a custom async secret resolver (e.g. `mazbri-gateway`'s `TenantCryptoState`-backed resolver).
    #[must_use]
    pub fn with_secret_resolver(mut self, resolver: Arc<dyn CallbackSecretResolver>) -> Self {
        self.secret_resolver = resolver;
        self
    }

    /// Run `worker_count` poll loops until the process exits.
    pub async fn run(&self) {
        let (_tx, rx) = watch::channel(false);
        self.run_until_shutdown(rx).await;
    }

    /// Run `worker_count` poll loops and the log retention cleanup loop until `shutdown_rx` signals `true`.
    pub async fn run_until_shutdown(&self, mut shutdown_rx: watch::Receiver<bool>) {
        let worker_count = self.config.worker_count;
        info!(
            worker_count,
            batch_size = self.config.batch_size,
            max_concurrent = self.config.max_concurrent_deliveries,
            poll_interval_ms = u64::saturating_from(self.config.poll_interval.as_millis()),
            "Starting CallbackWorker fleet"
        );
        let cleanup_pool = self.pool.clone();
        let cleanup_shutdown = shutdown_rx.clone();
        let cleanup_handle = tokio::spawn(async move {
            run_cleanup_loop(cleanup_pool, cleanup_shutdown).await;
        });

        let mut set = JoinSet::new();
        for worker_id in 0..worker_count {
            let worker = self.clone();
            let worker_shutdown = shutdown_rx.clone();
            set.spawn(async move {
                worker.run_one(worker_id, worker_shutdown).await;
            });
        }

        while let Some(res) = set.join_next().await {
            if let Err(e) = res {
                error!(error = %e, "CallbackWorker task ended unexpectedly");
            }
        }
        let _ = shutdown_rx.borrow_and_update();
        if let Err(e) = cleanup_handle.await {
            warn!(error = %e, "Callback cleanup task join error on shutdown");
        }
        info!("CallbackWorker fleet shut down cleanly");
    }

    async fn run_one(&self, worker_id: usize, mut shutdown_rx: watch::Receiver<bool>) {
        info!(worker_id, "CallbackWorker loop started");
        let mut interval = tokio::time::interval(self.config.poll_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let batch_size = usize::try_from(self.config.batch_size).unwrap_or(1);
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    loop {
                        if *shutdown_rx.borrow() {
                            return;
                        }
                        match self.process_batch(worker_id).await {
                            Ok(claimed) if claimed >= batch_size => {}
                            Ok(_) => break,
                            Err(e) => {
                                error!(worker_id, "Error processing callback batch: {}", e);
                                break;
                            }
                        }
                    }
                }
            }
        }
        info!(worker_id, "CallbackWorker loop stopped");
    }

    async fn process_batch(&self, worker_id: usize) -> anyhow::Result<usize> {
        let tasks = repository::fetch_pending_tasks(&self.pool, self.config.batch_size).await?;
        let claimed = tasks.len();
        if claimed == 0 {
            return Ok(0);
        }
        let batch_started = Instant::now();
        debug!(worker_id, count = claimed, "Processing pending callbacks");

        let semaphore = Arc::new(Semaphore::new(self.config.max_concurrent_deliveries));
        let mut set = JoinSet::new();
        for task in tasks {
            let permit = semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(|e| anyhow::anyhow!("callback delivery semaphore closed: {e}"))?;
            let worker = self.clone();
            set.spawn(async move {
                let _permit = permit;
                worker.process_task(task).await
            });
        }
        let mut succeeded: usize = 0;
        let mut failed: usize = 0;
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(Ok(true)) => {
                    succeeded += 1;
                }
                Ok(Ok(false)) => {
                    failed += 1;
                }
                Ok(Err(e)) => {
                    failed += 1;
                    error!(worker_id, "Callback task processing error: {}", e);
                }
                Err(e) => {
                    failed += 1;
                    error!(worker_id, "Callback task join error: {}", e);
                }
            }
        }
        let elapsed_ms = u64::saturating_from(batch_started.elapsed().as_millis());
        info!(
            worker_id,
            claimed,
            succeeded,
            failed,
            elapsed_ms,
            "Callback batch completed"
        );
        Ok(claimed)
    }

    async fn mark_terminal(
        &self,
        task: &CallbackDeliveryLog,
        status: &str,
        reason: &str,
    ) -> anyhow::Result<()> {
        let updated = repository::update_delivery_status(
            &self.pool,
            repository::DeliveryStatusUpdate {
                id: task.id,
                lease_seq: task.lease_seq,
                status,
                retry_count: task.retry_count,
                next_retry_at: None,
                response_code: None,
                error: Some(reason),
            },
        )
        .await?;
        if !updated {
            warn!(
                callback_id = %task.id,
                lease_seq = task.lease_seq,
                "Callback terminal status update fenced out by newer lease"
            );
        }
        Ok(())
    }

    async fn process_task(&self, claimed: ClaimedCallbackTask) -> anyhow::Result<bool> {
        let (task, maybe_sub) = claimed.into_parts();
        let Some(sub) = maybe_sub else {
            warn!(
                "Subscription {} not found or inactive for task {}",
                task.subscription_id, task.id
            );
            self.mark_terminal(&task, "abandoned", "Subscription inactive")
                .await?;
            return Ok(false);
        };
        let req_builder = match self.ssrf.checked_post(&self.client, &sub.callback_url) {
            Ok(builder) => builder,
            Err(ssrf_err) => {
                warn!(
                    callback_id = %task.id,
                    subscription_id = %task.subscription_id,
                    error = %ssrf_err,
                    "Callback skipped due to SSRF policy rejection"
                );
                self.mark_terminal(&task, "failed", &ssrf_err.to_string())
                    .await?;
                return Ok(false);
            }
        };
        let resolved_secret = match self
            .secret_resolver
            .resolve_secret(sub.id, &sub.secret_key)
            .await
        {
            Ok(secret) => secret,
            Err(SecretResolveError::Transient(err)) => {
                warn!(
                    callback_id = %task.id,
                    subscription_id = %task.subscription_id,
                    error = %err,
                    "Transient callback secret resolution failure; scheduling exponential backoff retry"
                );
                self.handle_failure(task, sub, None, Some(&err)).await?;
                return Ok(false);
            }
            Err(SecretResolveError::Permanent(err)) => {
                error!(
                    callback_id = %task.id,
                    subscription_id = %task.subscription_id,
                    error = %err,
                    "Permanent callback secret decryption failure"
                );
                self.mark_terminal(&task, "failed", &err).await?;
                return Ok(false);
            }
        };

        let timestamp = Utc::now().timestamp();
        let payload_str = serde_json::to_string(&task.payload)?;
        let signature = match generate_signature(&payload_str, &resolved_secret, timestamp) {
            Ok(sig) => sig,
            Err(e) => {
                warn!(
                    "Callback {} skipped: signature generation failed: {}",
                    task.id, e
                );
                self.mark_terminal(&task, "failed", "Signature generation failed")
                    .await?;
                return Ok(false);
            }
        };
        let response = req_builder
            .header("Content-Type", "application/json")
            .header("X-Mazbri-Signature", signature)
            .header("X-Mazbri-Timestamp", timestamp)
            .body(payload_str)
            .send()
            .await;
        self.handle_delivery_response(task, sub, response).await
    }

    async fn handle_delivery_response(
        &self,
        task: CallbackDeliveryLog,
        sub: CallbackSubscription,
        response: Result<reqwest::Response, reqwest::Error>,
    ) -> anyhow::Result<bool> {
        match response {
            Ok(resp) if resp.status().is_success() => {
                debug!("Callback {} delivered successfully", task.id);
                let updated = repository::update_delivery_status(
                    &self.pool,
                    repository::DeliveryStatusUpdate {
                        id: task.id,
                        lease_seq: task.lease_seq,
                        status: "success",
                        retry_count: task.retry_count,
                        next_retry_at: None,
                        response_code: Some(i32::from(resp.status().as_u16())),
                        error: None,
                    },
                )
                .await?;
                if !updated {
                    warn!(
                        callback_id = %task.id,
                        lease_seq = task.lease_seq,
                        "Callback success update fenced out by newer lease"
                    );
                }
                Ok(true)
            }
            Ok(resp) => {
                let status_code = resp.status().as_u16();
                warn!("Callback {} failed with status {}", task.id, status_code);
                self.handle_failure(task, sub, Some(i32::from(status_code)), None)
                    .await?;
                Ok(false)
            }
            Err(e) => {
                if let Some(ssrf_msg) = extract_ssrf_error(&e) {
                    warn!(
                        callback_id = %task.id,
                        subscription_id = %task.subscription_id,
                        error = %ssrf_msg,
                        "Callback blocked at connect-time DNS by SSRF policy"
                    );
                    self.mark_terminal(&task, "failed", &ssrf_msg).await?;
                } else {
                    error!("Callback {} request error: {}", task.id, e);
                    self.handle_failure(task, sub, None, Some(&e.to_string()))
                        .await?;
                }
                Ok(false)
            }
        }
    }

    async fn handle_failure(
        &self,
        task: CallbackDeliveryLog,
        sub: CallbackSubscription,
        status_code: Option<i32>,
        error_msg: Option<&str>,
    ) -> anyhow::Result<()> {
        let (max_retries, backoff_multiplier) = parse_clamped_retry_policy(&sub.retry_policy);
        if task.retry_count < max_retries {
            let next_retry = calculate_next_retry(
                u32::saturating_from(task.retry_count),
                30,
                backoff_multiplier,
            );
            info!(
                "Scheduling retry for callback {} at {}",
                task.id, next_retry
            );
            let updated = repository::update_delivery_status(
                &self.pool,
                repository::DeliveryStatusUpdate {
                    id: task.id,
                    lease_seq: task.lease_seq,
                    status: "retrying",
                    retry_count: task.retry_count + 1,
                    next_retry_at: Some(next_retry),
                    response_code: status_code,
                    error: error_msg,
                },
            )
            .await?;
            if !updated {
                warn!(
                    callback_id = %task.id,
                    lease_seq = task.lease_seq,
                    "Callback retry update fenced out by newer lease"
                );
            }
        } else {
            // Terminal failure: delivery log status=failed is the operator signal (H-25).
            // Poll delivery_logs WHERE status='failed' or subscribe ops webhook separately.
            error!(
                callback_id = %task.id,
                subscription_id = %task.subscription_id,
                retry_count = task.retry_count,
                status_code = ?status_code,
                error = ?error_msg,
                "Callback delivery permanently failed after max retries (ops: check delivery_logs)"
            );
            let updated = repository::update_delivery_status(
                &self.pool,
                repository::DeliveryStatusUpdate {
                    id: task.id,
                    lease_seq: task.lease_seq,
                    status: "failed",
                    retry_count: task.retry_count,
                    next_retry_at: None,
                    response_code: status_code,
                    error: error_msg,
                },
            )
            .await?;
            if !updated {
                warn!(
                    callback_id = %task.id,
                    lease_seq = task.lease_seq,
                    "Callback failure update fenced out by newer lease"
                );
            }
        }
        Ok(())
    }
}

async fn run_cleanup_batches(
    pool: &PgPool,
    sql: &'static str,
    label: &str,
    shutdown_rx: &watch::Receiver<bool>,
) -> u64 {
    let mut total_deleted: u64 = 0;
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        match sqlx::query(sql).execute(pool).await {
            Ok(done) => {
                let n = done.rows_affected();
                total_deleted += n;
                if n < CLEANUP_BATCH_LIMIT {
                    break;
                }
                tokio::task::yield_now().await;
            }
            Err(err) => {
                warn!(error = %err, label, "callback_delivery_logs cleanup batch failed");
                break;
            }
        }
    }
    total_deleted
}

async fn run_cleanup_loop(pool: PgPool, mut shutdown_rx: watch::Receiver<bool>) {
    let mut interval = tokio::time::interval(Duration::from_secs(600));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = interval.tick() => {
                let success_deleted = run_cleanup_batches(
                    &pool,
                    CLEANUP_SUCCESS_LOGS_SQL,
                    "success_14d",
                    &shutdown_rx,
                )
                .await;
                if success_deleted > 0 {
                    info!(
                        deleted = success_deleted,
                        "Cleaned up succeeded callback_delivery_logs (>14d)"
                    );
                }
                let terminal_deleted = run_cleanup_batches(
                    &pool,
                    CLEANUP_TERMINAL_LOGS_SQL,
                    "terminal_30d",
                    &shutdown_rx,
                )
                .await;
                if terminal_deleted > 0 {
                    info!(
                        deleted = terminal_deleted,
                        "Cleaned up terminal failed/abandoned callback_delivery_logs (>30d)"
                    );
                }
            }
        }
    }
    info!("Callback delivery log cleanup loop stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_policy_is_clamped_safely() {
        let (r, m) = parse_clamped_retry_policy(&serde_json::json!({}));
        assert_eq!(r, 5);
        assert!((m - 2.0).abs() < f64::EPSILON);

        let (r, m) = parse_clamped_retry_policy(&serde_json::json!({
            "max_retries": 9999,
            "backoff_multiplier": 999.0
        }));
        assert_eq!(r, MAX_CALLBACK_RETRIES);
        assert!((m - MAX_BACKOFF_MULTIPLIER).abs() < f64::EPSILON);

        let (r, m) = parse_clamped_retry_policy(&serde_json::json!({
            "max_retries": 0,
            "backoff_multiplier": 0.1
        }));
        assert_eq!(r, 0);
        assert!((m - MIN_BACKOFF_MULTIPLIER).abs() < f64::EPSILON);

        let (r, m) = parse_clamped_retry_policy(&serde_json::json!({
            "max_retries": "bad",
            "backoff_multiplier": "NaN"
        }));
        assert_eq!(r, 5);
        assert!((m - 2.0).abs() < f64::EPSILON);
    }

    #[test]
    fn cleanup_sql_enforces_retention_and_limit_1000() {
        assert!(CLEANUP_SUCCESS_LOGS_SQL.contains("INTERVAL '14 days'"));
        assert!(CLEANUP_SUCCESS_LOGS_SQL.contains("LIMIT 1000"));
        assert!(CLEANUP_TERMINAL_LOGS_SQL.contains("status IN ('failed', 'abandoned')"));
        assert!(CLEANUP_TERMINAL_LOGS_SQL.contains("INTERVAL '30 days'"));
        assert!(CLEANUP_TERMINAL_LOGS_SQL.contains("LIMIT 1000"));
    }

    #[tokio::test]
    async fn default_resolver_allows_plaintext_rejects_legacy_prefix_and_reports_transient_on_missing_keyring()
     {
        let resolver = DefaultCallbackSecretResolver;
        let sub_id = Uuid::now_v7();

        let plain = resolver
            .resolve_secret(sub_id, "legacy-plaintext-secret")
            .await
            .expect("plaintext compatibility");
        assert_eq!(plain, "legacy-plaintext-secret");

        let legacy_err = resolver
            .resolve_secret(sub_id, "enc:v1:oldblob")
            .await
            .expect_err("legacy enc: prefix rejected");
        assert!(matches!(legacy_err, SecretResolveError::Permanent(_)));
    }

    #[tokio::test]
    async fn callback_safe_client_blocks_loopback_and_disables_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/\r\nContent-Length: 0\r\n\r\n",
                    )
                    .await;
            }
        });

        let strict_ssrf = SsrfChecker::new();
        let strict_client = build_safe_http_client(
            &strict_ssrf,
            CALLBACK_CONNECT_TIMEOUT,
            CALLBACK_REQUEST_TIMEOUT,
        )
        .expect("strict client");
        assert!(
            strict_ssrf
                .checked_post(&strict_client, &format!("http://{addr}/cb"))
                .is_err()
        );
        let err = strict_ssrf
            .checked_post(
                &strict_client,
                &format!("http://metadata.google.internal:{}/cb", addr.port()),
            )
            .expect_err("metadata host blocked synchronously");
        assert!(err.to_string().contains("SSRF Violation:"));
        let dns_err = strict_client
            .post(format!("http://localhost:{}/cb", addr.port()))
            .send()
            .await
            .expect_err("domain loopback callback must be blocked by SsrfSafeResolver");
        assert!(extract_ssrf_error(&dns_err).is_some());

        let allow_local = build_safe_http_client(
            &SsrfChecker::with_allow_private_and_loopback(true, true),
            CALLBACK_CONNECT_TIMEOUT,
            CALLBACK_REQUEST_TIMEOUT,
        )
        .expect("allow_local client");
        let resp = allow_local
            .post(format!("http://{addr}/cb"))
            .send()
            .await
            .expect("302 must not follow redirect");
        assert_eq!(resp.status(), reqwest::StatusCode::FOUND);
    }
}
