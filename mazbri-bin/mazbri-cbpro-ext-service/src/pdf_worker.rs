use crate::db::{cached_record_from_row, write_snapshot_to_redis};
use anyhow::Result;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use mazbri_core::net::{SsrfChecker, extract_ssrf_error};
use mazbri_core::redis::RedisClient;
use mazbri_payload_vault::{
    KeyringProvider, PayloadVaultStore, SHARED_SCOPE_KEY, VaultAadContext, VaultEncryptionMode,
    build_report_pdf_object_key, sha256_hex,
};
use reqwest::{Method, StatusCode};
use sqlx::{PgPool, Row};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{debug, info, warn};
use url::Url;

pub const MAX_CONCURRENT_PDF_JOBS: usize = 2;
pub const PDF_JOB_HARD_TIMEOUT: Duration = Duration::from_secs(90);
pub const MAX_PDF_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_PDF_REDIRECTS: usize = 3;
pub const PDF_RETRY_BACKOFF_SECS: [i32; 3] = [15, 60, 180];

const CLAIM_PDF_JOBS_SQL: &str = r"
WITH claimed AS (
    SELECT scope_key, product_id, biz_fingerprint, pdf_source_url,
           pdf_retry_count, upstream_at, expires_at, vault_encryption
    FROM mazbri_cbpro.payload_snapshots
    WHERE pdf_status = 'pending'
      AND (expires_at > NOW() OR updated_at + make_interval(secs => $1) > NOW())
      AND (pdf_next_retry_at IS NULL OR pdf_next_retry_at <= NOW())
    ORDER BY COALESCE(pdf_next_retry_at, updated_at) ASC
    LIMIT $2
    FOR UPDATE SKIP LOCKED
)
UPDATE mazbri_cbpro.payload_snapshots AS target
SET pdf_next_retry_at = NOW() + INTERVAL '150 seconds',
    updated_at = NOW()
FROM claimed
WHERE target.scope_key = claimed.scope_key
  AND target.product_id = claimed.product_id
  AND target.biz_fingerprint = claimed.biz_fingerprint
  AND target.upstream_at = claimed.upstream_at
RETURNING
    target.scope_key, target.product_id, target.biz_fingerprint,
    target.pdf_source_url, target.pdf_retry_count, target.upstream_at, target.expires_at,
    target.vault_encryption
";

const ACTIVATE_PDF_SQL: &str = r"
UPDATE mazbri_cbpro.payload_snapshots
SET pdf_object_key = $1, pdf_status = 'ready', pdf_source_url = NULL,
    pdf_next_retry_at = NULL, updated_at = NOW()
WHERE scope_key = $2 AND product_id = $3 AND biz_fingerprint = $4 AND upstream_at = $5
RETURNING storage_tier, inline_body, snapshot_object_key, pdf_object_key,
          pdf_status, response_ct, response_sha256, upstream_at, expires_at
";

const RETRY_PDF_SQL: &str = r"
UPDATE mazbri_cbpro.payload_snapshots
SET pdf_retry_count = $1,
    pdf_next_retry_at = NOW() + make_interval(secs => $2),
    updated_at = NOW()
WHERE scope_key = $3 AND product_id = $4 AND biz_fingerprint = $5 AND upstream_at = $6
";

const FAIL_PDF_SQL: &str = r"
UPDATE mazbri_cbpro.payload_snapshots
SET pdf_status = 'failed',
    pdf_source_url = NULL,
    pdf_next_retry_at = NULL,
    updated_at = NOW()
WHERE scope_key = $1 AND product_id = $2 AND biz_fingerprint = $3 AND upstream_at = $4
";

#[derive(Debug, Clone)]
pub struct ClaimedPdfJob {
    pub scope_key: String,
    pub product_id: String,
    pub biz_fingerprint: String,
    pub pdf_source_url: String,
    pub pdf_retry_count: i16,
    pub upstream_at: DateTime<Utc>,
    pub vault_encryption: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PdfFetchError {
    Transient(String),
    Permanent(String),
}

impl std::fmt::Display for PdfFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transient(msg) | Self::Permanent(msg) => f.write_str(msg),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PdfRetryAction {
    ScheduleRetry {
        next_retry_count: i16,
        backoff_secs: i32,
    },
    MarkFailed,
}

#[must_use]
pub fn decide_pdf_retry_action(current_retry_count: i16, err: &PdfFetchError) -> PdfRetryAction {
    match err {
        PdfFetchError::Permanent(_) => PdfRetryAction::MarkFailed,
        PdfFetchError::Transient(_) => {
            if let Ok(idx) = usize::try_from(current_retry_count)
                && let Some(&backoff_secs) = PDF_RETRY_BACKOFF_SECS.get(idx)
            {
                PdfRetryAction::ScheduleRetry {
                    next_retry_count: current_retry_count.saturating_add(1),
                    backoff_secs,
                }
            } else {
                PdfRetryAction::MarkFailed
            }
        }
    }
}

fn is_redirect_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

async fn fetch_with_ssrf_redirects(
    ssrf_checker: &SsrfChecker,
    client: &reqwest::Client,
    initial_url: &str,
) -> std::result::Result<reqwest::Response, PdfFetchError> {
    let mut current_url = initial_url.trim().to_string();
    for hop in 0..=MAX_PDF_REDIRECTS {
        let req_builder = ssrf_checker
            .checked_request(client, Method::GET, &current_url)
            .map_err(|e| PdfFetchError::Permanent(e.to_string()))?;

        let response = req_builder.send().await.map_err(|e| {
            if let Some(ssrf_msg) = extract_ssrf_error(&e) {
                PdfFetchError::Permanent(ssrf_msg)
            } else {
                PdfFetchError::Transient(format!("PDF download request failed: {e}"))
            }
        })?;

        let status = response.status();
        if is_redirect_status(status) {
            if hop >= MAX_PDF_REDIRECTS {
                return Err(PdfFetchError::Permanent(format!(
                    "PDF download exceeded {MAX_PDF_REDIRECTS} redirect hops"
                )));
            }
            let loc = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    PdfFetchError::Permanent(format!(
                        "redirect HTTP {} missing Location header",
                        status.as_u16()
                    ))
                })?;
            let base = Url::parse(&current_url)
                .map_err(|e| PdfFetchError::Permanent(format!("invalid base URL: {e}")))?;
            current_url = base
                .join(loc)
                .map_err(|e| PdfFetchError::Permanent(format!("invalid redirect Location: {e}")))?
                .to_string();
            continue;
        }

        if status == StatusCode::OK {
            return Ok(response);
        }
        if status == StatusCode::REQUEST_TIMEOUT
            || status == StatusCode::TOO_MANY_REQUESTS
            || status.is_server_error()
        {
            return Err(PdfFetchError::Transient(format!(
                "PDF upstream returned transient HTTP {}",
                status.as_u16()
            )));
        }
        return Err(PdfFetchError::Permanent(format!(
            "PDF upstream returned HTTP {}",
            status.as_u16()
        )));
    }
    Err(PdfFetchError::Permanent(
        "PDF download produced no response".into(),
    ))
}

async fn stream_and_verify_pdf(
    mut response: reqwest::Response,
) -> std::result::Result<Vec<u8>, PdfFetchError> {
    if let Some(content_len) = response.content_length()
        && content_len > u64::try_from(MAX_PDF_BYTES).unwrap_or(u64::MAX)
    {
        return Err(PdfFetchError::Permanent(format!(
            "PDF Content-Length {content_len} exceeds 32 MiB limit"
        )));
    }

    let initial_cap = response
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .map_or(0, |l| l.min(MAX_PDF_BYTES).min(64 * 1024));
    let mut buf = Vec::with_capacity(initial_cap);
    let mut magic_checked = false;

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| PdfFetchError::Transient(format!("PDF stream chunk failed: {e}")))?
    {
        let next_len = buf
            .len()
            .checked_add(chunk.len())
            .ok_or_else(|| PdfFetchError::Permanent("PDF stream length overflow".to_string()))?;
        if next_len > MAX_PDF_BYTES {
            return Err(PdfFetchError::Permanent(
                "PDF stream exceeded 32 MiB limit".to_string(),
            ));
        }
        buf.extend_from_slice(&chunk);
        if !magic_checked && buf.len() >= 5 {
            if !buf.starts_with(b"%PDF-") {
                return Err(PdfFetchError::Permanent(
                    "response payload does not start with %PDF- magic header".to_string(),
                ));
            }
            magic_checked = true;
        }
    }

    if buf.len() < 5 || !buf.starts_with(b"%PDF-") {
        return Err(PdfFetchError::Permanent(
            "response payload is smaller than 5 bytes or missing %PDF- magic header".to_string(),
        ));
    }
    Ok(buf)
}

/// Downloads a PDF over up to 3 SSRF-validated redirects, enforcing a 32 MiB ceiling and `%PDF-` magic header.
///
/// # Errors
///
/// Returns [`PdfFetchError::Transient`] for network timeouts, HTTP `408`/`429`/`5xx`, or
/// [`PdfFetchError::Permanent`] for SSRF blocks, non-retryable `4xx`, redirect overflow, `>32 MiB`,
/// or non-PDF payloads.
pub async fn download_and_validate_pdf(
    ssrf_checker: &SsrfChecker,
    client: &reqwest::Client,
    initial_url: &str,
) -> std::result::Result<Vec<u8>, PdfFetchError> {
    let response = fetch_with_ssrf_redirects(ssrf_checker, client, initial_url).await?;
    stream_and_verify_pdf(response).await
}

/// Seals downloaded PDF bytes into `MZPV\x01`, immediately drops plaintext bytes, and writes to `vault_store`.
///
/// # Errors
///
/// Returns [`PdfFetchError::Transient`] on transient keyring/S3 errors, or [`PdfFetchError::Permanent`] otherwise.
pub async fn seal_and_store_pdf(
    keyring: &KeyringProvider,
    vault_store: &dyn PayloadVaultStore,
    job: &ClaimedPdfJob,
    pdf_bytes: Vec<u8>,
) -> std::result::Result<String, PdfFetchError> {
    let pdf_sha256 = sha256_hex(&pdf_bytes);
    let pdf_object_key = build_report_pdf_object_key(
        &job.scope_key,
        &job.product_id,
        &job.biz_fingerprint,
        &pdf_sha256,
    );
    let mode = job
        .vault_encryption
        .as_deref()
        .and_then(|raw| VaultEncryptionMode::parse(raw).ok())
        .unwrap_or_else(|| {
            if job.scope_key == SHARED_SCOPE_KEY {
                VaultEncryptionMode::PlatformSealed
            } else {
                VaultEncryptionMode::TenantSealed
            }
        });
    let sealed = keyring
        .seal_envelope(
            mode,
            VaultAadContext::ReportPdf {
                scope_key: &job.scope_key,
                object_key: &pdf_object_key,
            },
            &pdf_bytes,
        )
        .await
        .map_err(|e| {
            if e.is_transient() {
                PdfFetchError::Transient(format!("seal PDF failed: {e}"))
            } else {
                PdfFetchError::Permanent(format!("seal PDF failed: {e}"))
            }
        })?;
    drop(pdf_bytes);

    vault_store
        .put_object(
            &pdf_object_key,
            "application/octet-stream",
            Bytes::from(sealed),
        )
        .await
        .map_err(|e| {
            if e.is_transient() {
                PdfFetchError::Transient(format!("RustFS PDF PUT transient error: {e}"))
            } else {
                PdfFetchError::Permanent(format!("RustFS PDF PUT error: {e}"))
            }
        })?;

    Ok(pdf_object_key)
}

pub struct PdfWorker {
    db: PgPool,
    redis: Option<RedisClient>,
    vault_store: Arc<dyn PayloadVaultStore>,
    keyring: KeyringProvider,
    ssrf_checker: SsrfChecker,
    safe_client: reqwest::Client,
    fallback_grace_secs: u64,
    hot_cache_max_ttl_secs: u64,
    semaphore: Arc<Semaphore>,
}

impl PdfWorker {
    /// Builds a [`PdfWorker`] with a 3-hop SSRF-safe HTTP client (`connect=5s`, `total=25s`).
    ///
    /// # Errors
    ///
    /// Returns an error if the SSRF-safe `reqwest::Client` cannot be constructed.
    pub fn new(
        db: PgPool,
        redis: Option<RedisClient>,
        vault_store: Arc<dyn PayloadVaultStore>,
        keyring: KeyringProvider,
        ssrf_checker: SsrfChecker,
        fallback_grace_secs: u64,
        hot_cache_max_ttl_secs: u64,
    ) -> Result<Self> {
        let safe_client = ssrf_checker
            .build_safe_http_client(Duration::from_secs(5), Duration::from_secs(25))
            .map_err(|e| anyhow::anyhow!("build SSRF-safe PDF client failed: {e}"))?;
        Ok(Self {
            db,
            redis,
            vault_store,
            keyring,
            ssrf_checker,
            safe_client,
            fallback_grace_secs,
            hot_cache_max_ttl_secs,
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_PDF_JOBS)),
        })
    }

    #[must_use]
    pub fn spawn(self, shutdown: mazbri_service::CancellationToken) -> tokio::task::JoinHandle<()> {
        let worker = Arc::new(self);
        tokio::spawn(async move {
            worker.run(shutdown).await;
        })
    }

    async fn run(self: Arc<Self>, shutdown: mazbri_service::CancellationToken) {
        info!("PDF worker started (concurrency = {MAX_CONCURRENT_PDF_JOBS})");
        while !shutdown.is_cancelled() {
            let first = tokio::select! {
                () = shutdown.cancelled() => break,
                res = self.semaphore.clone().acquire_owned() => {
                    match res {
                        Ok(p) => p,
                        Err(_) => break,
                    }
                }
            };
            let mut permits: Vec<OwnedSemaphorePermit> =
                Vec::with_capacity(MAX_CONCURRENT_PDF_JOBS);
            permits.push(first);
            if let Ok(second) = self.semaphore.clone().try_acquire_owned() {
                permits.push(second);
            }

            let avail = i64::try_from(permits.len()).unwrap_or(1);
            match self.claim_jobs(avail).await {
                Ok(jobs) if jobs.is_empty() => {
                    drop(permits);
                    tokio::select! {
                        () = shutdown.cancelled() => break,
                        () = tokio::time::sleep(Duration::from_secs(1)) => {}
                    }
                }
                Ok(jobs) => {
                    let mut permit_iter = permits.into_iter();
                    for job in jobs {
                        let Some(permit) = permit_iter.next() else {
                            break;
                        };
                        let worker = Arc::clone(&self);
                        tokio::spawn(async move {
                            let _permit = permit;
                            worker.execute_claimed_job(job).await;
                        });
                    }
                    // Unused permits (if claimed < avail) drop here automatically.
                }
                Err(e) => {
                    drop(permits);
                    warn!(error = %e, "PDF worker claim query failed; retry in 2s");
                    tokio::select! {
                        () = shutdown.cancelled() => break,
                        () = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                }
            }
        }

        // Wait up to 10s for in-flight PDF jobs to release permits cleanly.
        let max_permits = u32::try_from(MAX_CONCURRENT_PDF_JOBS).unwrap_or(2);
        let _ = tokio::time::timeout(
            Duration::from_secs(10),
            self.semaphore.acquire_many(max_permits),
        )
        .await;
        info!("PDF worker stopped");
    }

    async fn claim_jobs(&self, limit: i64) -> Result<Vec<ClaimedPdfJob>> {
        let grace_secs = i32::try_from(self.fallback_grace_secs).unwrap_or(i32::MAX);
        let rows = sqlx::query(CLAIM_PDF_JOBS_SQL)
            .bind(grace_secs)
            .bind(limit)
            .fetch_all(&self.db)
            .await?;
        let mut jobs = Vec::with_capacity(rows.len());
        for row in rows {
            let Some(pdf_source_url) = row.get::<Option<String>, _>("pdf_source_url") else {
                continue;
            };
            jobs.push(ClaimedPdfJob {
                scope_key: row.get("scope_key"),
                product_id: row.get("product_id"),
                biz_fingerprint: row.get("biz_fingerprint"),
                pdf_source_url,
                pdf_retry_count: row.get("pdf_retry_count"),
                upstream_at: row.get("upstream_at"),
                vault_encryption: row.get("vault_encryption"),
            });
        }
        Ok(jobs)
    }

    async fn execute_claimed_job(&self, job: ClaimedPdfJob) {
        let outcome = tokio::time::timeout(PDF_JOB_HARD_TIMEOUT, async {
            let pdf_bytes = download_and_validate_pdf(
                &self.ssrf_checker,
                &self.safe_client,
                &job.pdf_source_url,
            )
            .await?;
            seal_and_store_pdf(&self.keyring, &*self.vault_store, &job, pdf_bytes).await
        })
        .await;

        let result = match outcome {
            Ok(inner) => inner,
            Err(_) => Err(PdfFetchError::Transient(format!(
                "PDF job timed out after {}s",
                PDF_JOB_HARD_TIMEOUT.as_secs()
            ))),
        };

        match result {
            Ok(pdf_object_key) => {
                if let Err(err) = self.activate_ready_pdf(&job, &pdf_object_key).await {
                    warn!(
                        scope_key = %job.scope_key,
                        product_id = %job.product_id,
                        error = %err,
                        "Failed to activate ready PDF in PostgreSQL"
                    );
                }
            }
            Err(fetch_err) => {
                if let Err(err) = self.record_pdf_failure(&job, &fetch_err).await {
                    warn!(
                        scope_key = %job.scope_key,
                        product_id = %job.product_id,
                        error = %err,
                        "Failed to record PDF retry/failure in PostgreSQL"
                    );
                }
            }
        }
    }

    async fn activate_ready_pdf(&self, job: &ClaimedPdfJob, pdf_object_key: &str) -> Result<()> {
        let row = sqlx::query(ACTIVATE_PDF_SQL)
            .bind(pdf_object_key)
            .bind(&job.scope_key)
            .bind(&job.product_id)
            .bind(&job.biz_fingerprint)
            .bind(job.upstream_at)
            .fetch_optional(&self.db)
            .await?;

        let Some(row) = row else {
            debug!(
                scope_key = %job.scope_key,
                product_id = %job.product_id,
                "PDF activation skipped due to newer upstream_at version"
            );
            return Ok(());
        };

        let record = cached_record_from_row(&row);
        if let Some(ref redis) = self.redis
            && let Err(err) = write_snapshot_to_redis(
                redis,
                &job.scope_key,
                &job.product_id,
                &job.biz_fingerprint,
                &record,
                self.fallback_grace_secs,
                self.hot_cache_max_ttl_secs,
            )
            .await
        {
            warn!(
                scope_key = %job.scope_key,
                product_id = %job.product_id,
                error = %err,
                "Redis write-through after PDF ready failed"
            );
        }
        Ok(())
    }

    async fn record_pdf_failure(&self, job: &ClaimedPdfJob, err: &PdfFetchError) -> Result<()> {
        match decide_pdf_retry_action(job.pdf_retry_count, err) {
            PdfRetryAction::ScheduleRetry {
                next_retry_count,
                backoff_secs,
            } => {
                warn!(
                    scope_key = %job.scope_key,
                    product_id = %job.product_id,
                    retry_count = next_retry_count,
                    backoff_secs,
                    reason = %err,
                    "PDF download failed transiently; scheduling backoff retry"
                );
                sqlx::query(RETRY_PDF_SQL)
                    .bind(next_retry_count)
                    .bind(backoff_secs)
                    .bind(&job.scope_key)
                    .bind(&job.product_id)
                    .bind(&job.biz_fingerprint)
                    .bind(job.upstream_at)
                    .execute(&self.db)
                    .await?;
            }
            PdfRetryAction::MarkFailed => {
                warn!(
                    scope_key = %job.scope_key,
                    product_id = %job.product_id,
                    retry_count = job.pdf_retry_count,
                    reason = %err,
                    "PDF download permanently failed"
                );
                sqlx::query(FAIL_PDF_SQL)
                    .bind(&job.scope_key)
                    .bind(&job.product_id)
                    .bind(&job.biz_fingerprint)
                    .bind(job.upstream_at)
                    .execute(&self.db)
                    .await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mazbri_core::RootMaterialKeyring;
    use mazbri_payload_vault::{InMemoryVaultStore, open_envelope};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_http_server<F>(handler: F) -> String
    where
        F: Fn(&str) -> Vec<u8> + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let resp = h(path);
                    let _ = sock.write_all(&resp).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn three_hop_redirect_with_relative_location_succeeds_and_fourth_redirect_or_ssrf_is_blocked()
     {
        let base_url = spawn_http_server(|path| match path {
            "/start" => {
                b"HTTP/1.1 302 Found\r\nLocation: /hop1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            }
            "/hop1" => {
                b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /sub/hop2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            }
            "/sub/hop2" => {
                b"HTTP/1.1 301 Moved Permanently\r\nLocation: ../hop3.pdf\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            }
            "/hop3.pdf" => {
                b"HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: 12\r\nConnection: close\r\n\r\n%PDF-1.7\nend"
                    .to_vec()
            }
            "/loop1" => {
                b"HTTP/1.1 302 Found\r\nLocation: /loop2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            }
            "/loop2" => {
                b"HTTP/1.1 302 Found\r\nLocation: /loop3\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            }
            "/loop3" => {
                b"HTTP/1.1 302 Found\r\nLocation: /loop4\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            }
            "/loop4" => {
                b"HTTP/1.1 302 Found\r\nLocation: /hop3.pdf\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            }
            "/ssrf-hop" => {
                b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            }
            "/not-pdf" => {
                b"HTTP/1.1 200 OK\r\nContent-Length: 15\r\nConnection: close\r\n\r\n<html>no</html>"
                    .to_vec()
            }
            "/too-big-header" => {
                let over = MAX_PDF_BYTES + 1;
                format!("HTTP/1.1 200 OK\r\nContent-Length: {over}\r\nConnection: close\r\n\r\n")
                    .into_bytes()
            }
            "/503" => {
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            }
            _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        })
        .await;

        let checker = SsrfChecker::with_allow_private_and_loopback(true, true);
        let client = checker
            .build_safe_http_client(Duration::from_secs(2), Duration::from_secs(5))
            .expect("client");

        // 3 redirects + relative Location resolution -> succeeds.
        let pdf = download_and_validate_pdf(&checker, &client, &format!("{base_url}/start"))
            .await
            .expect("3-hop PDF succeeds");
        assert_eq!(pdf, b"%PDF-1.7\nend");

        // >3 redirects -> rejected permanently (actually 3rd hop redirects to /loop3 which redirects 4th time).
        let err_4hop = download_and_validate_pdf(&checker, &client, &format!("{base_url}/loop1"))
            .await
            .expect_err("4th redirect must fail");
        assert!(matches!(err_4hop, PdfFetchError::Permanent(_)));

        // Redirect hop targeting cloud metadata IP -> blocked by SsrfChecker on hop!
        let err_ssrf =
            download_and_validate_pdf(&checker, &client, &format!("{base_url}/ssrf-hop"))
                .await
                .expect_err("SSRF hop must fail");
        assert!(matches!(err_ssrf, PdfFetchError::Permanent(_)));

        // Non-%PDF- payload -> rejected permanently.
        let err_magic =
            download_and_validate_pdf(&checker, &client, &format!("{base_url}/not-pdf"))
                .await
                .expect_err("non-PDF must fail");
        assert!(matches!(err_magic, PdfFetchError::Permanent(_)));

        // Content-Length > 32 MiB -> rejected permanently.
        let err_big =
            download_and_validate_pdf(&checker, &client, &format!("{base_url}/too-big-header"))
                .await
                .expect_err(">32 MiB must fail");
        assert!(matches!(err_big, PdfFetchError::Permanent(_)));

        // 503 -> transient.
        let err_503 = download_and_validate_pdf(&checker, &client, &format!("{base_url}/503"))
            .await
            .expect_err("503 transient");
        assert!(matches!(err_503, PdfFetchError::Transient(_)));
    }

    #[tokio::test]
    async fn seal_and_store_pdf_uses_report_pdf_aad_and_retry_schedule_enforces_version_gate_sql() {
        let store = InMemoryVaultStore::new();
        let kr = KeyringProvider::from_static_keyring(
            RootMaterialKeyring::from_raw_keys(
                Some("v1".to_string()),
                true,
                [("v1".to_string(), [0x77u8; 32])],
            )
            .expect("kr"),
        );
        let job = ClaimedPdfJob {
            scope_key: SHARED_SCOPE_KEY.to_string(),
            product_id: "8000000001".to_string(),
            biz_fingerprint: "b".repeat(64),
            pdf_source_url: "https://example.com/r.pdf".to_string(),
            pdf_retry_count: 0,
            upstream_at: Utc::now(),
            vault_encryption: None,
        };
        let key = seal_and_store_pdf(&kr, &store, &job, b"%PDF-1.5\nbody".to_vec())
            .await
            .expect("seal and put");
        assert!(key.starts_with("v1/reports/__shared__/8000000001/"));
        let stored = store
            .get_object(&key, 1024)
            .await
            .expect("get")
            .expect("exists");
        let root_kr = kr.current().expect("kr");
        let plain = open_envelope(
            Some(&root_kr),
            VaultAadContext::ReportPdf {
                scope_key: SHARED_SCOPE_KEY,
                object_key: &key,
            },
            &stored,
            1024,
        )
        .expect("open");
        assert_eq!(plain, b"%PDF-1.5\nbody");

        // Plain vault_encryption mode must succeed and open without any root keyring.
        let plain_job = ClaimedPdfJob {
            scope_key: "tenant-plain".to_string(),
            product_id: "8000000001".to_string(),
            biz_fingerprint: "c".repeat(64),
            pdf_source_url: "https://example.com/plain.pdf".to_string(),
            pdf_retry_count: 0,
            upstream_at: Utc::now(),
            vault_encryption: Some("plain".to_string()),
        };
        let plain_key = seal_and_store_pdf(&kr, &store, &plain_job, b"%PDF-1.5\nplain".to_vec())
            .await
            .expect("plain seal and put");
        let plain_stored = store
            .get_object(&plain_key, 1024)
            .await
            .expect("get plain")
            .expect("plain exists");
        let plain_opened = open_envelope(
            None,
            VaultAadContext::ReportPdf {
                scope_key: "tenant-plain",
                object_key: &plain_key,
            },
            &plain_stored,
            1024,
        )
        .expect("open plain without keyring");
        assert_eq!(plain_opened, b"%PDF-1.5\nplain");

        // Retry schedule: 15s -> 60s -> 180s -> failed.
        let t = PdfFetchError::Transient("timeout".into());
        assert_eq!(
            decide_pdf_retry_action(0, &t),
            PdfRetryAction::ScheduleRetry {
                next_retry_count: 1,
                backoff_secs: 15
            }
        );
        assert_eq!(
            decide_pdf_retry_action(1, &t),
            PdfRetryAction::ScheduleRetry {
                next_retry_count: 2,
                backoff_secs: 60
            }
        );
        assert_eq!(
            decide_pdf_retry_action(2, &t),
            PdfRetryAction::ScheduleRetry {
                next_retry_count: 3,
                backoff_secs: 180
            }
        );
        assert_eq!(decide_pdf_retry_action(3, &t), PdfRetryAction::MarkFailed);
        assert_eq!(
            decide_pdf_retry_action(0, &PdfFetchError::Permanent("404".into())),
            PdfRetryAction::MarkFailed
        );

        // Version-gate predicate must be present on activation, retry, and permanent failure SQL.
        for sql in [ACTIVATE_PDF_SQL, RETRY_PDF_SQL, FAIL_PDF_SQL] {
            assert!(sql.contains("AND upstream_at ="));
        }
        assert!(CLAIM_PDF_JOBS_SQL.contains("FOR UPDATE SKIP LOCKED"));
    }

    async fn spawn_chunked_pdf_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/");

                    let target_len = match path {
                        "/chunked-exact-32m" => MAX_PDF_BYTES,
                        "/chunked-over-32m" => MAX_PDF_BYTES + 1,
                        _ => {
                            let _ = sock
                                .write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                )
                                .await;
                            return;
                        }
                    };

                    if sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                        )
                        .await
                        .is_err()
                    {
                        return;
                    }

                    let prefix = b"%PDF-1.7\n";
                    let first_hdr = format!("{:x}\r\n", prefix.len());
                    if sock.write_all(first_hdr.as_bytes()).await.is_err()
                        || sock.write_all(prefix).await.is_err()
                        || sock.write_all(b"\r\n").await.is_err()
                    {
                        return;
                    }

                    let block = vec![b'A'; 256 * 1024];
                    let mut sent = prefix.len();
                    while sent < target_len {
                        let chunk_len = (target_len - sent).min(block.len());
                        let hdr = format!("{chunk_len:x}\r\n");
                        if sock.write_all(hdr.as_bytes()).await.is_err()
                            || sock.write_all(&block[..chunk_len]).await.is_err()
                            || sock.write_all(b"\r\n").await.is_err()
                        {
                            return;
                        }
                        sent += chunk_len;
                    }
                    let _ = sock.write_all(b"0\r\n\r\n").await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn chunked_streaming_enforces_32mib_without_content_length_and_rejects_missing_location()
    {
        let redirect_url = spawn_http_server(|path| match path {
            "/no-loc" => {
                b"HTTP/1.1 302 Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
            "/empty-loc" => {
                b"HTTP/1.1 307 Temporary Redirect\r\nLocation:   \r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
            _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        })
        .await;
        let chunked_url = spawn_chunked_pdf_server().await;

        let checker = SsrfChecker::with_allow_private_and_loopback(true, true);
        let client = checker
            .build_safe_http_client(Duration::from_secs(2), Duration::from_secs(10))
            .expect("client");

        let err_no_loc =
            download_and_validate_pdf(&checker, &client, &format!("{redirect_url}/no-loc"))
                .await
                .expect_err("302 without Location must fail permanently");
        assert!(
            matches!(err_no_loc, PdfFetchError::Permanent(ref m) if m.contains("missing Location header")),
            "unexpected error: {err_no_loc:?}"
        );

        let err_empty_loc =
            download_and_validate_pdf(&checker, &client, &format!("{redirect_url}/empty-loc"))
                .await
                .expect_err("307 with blank Location must fail permanently");
        assert!(
            matches!(err_empty_loc, PdfFetchError::Permanent(ref m) if m.contains("missing Location header")),
            "unexpected error: {err_empty_loc:?}"
        );

        let exact = download_and_validate_pdf(
            &checker,
            &client,
            &format!("{chunked_url}/chunked-exact-32m"),
        )
        .await
        .expect("chunked 32 MiB exact limit must succeed");
        assert_eq!(exact.len(), MAX_PDF_BYTES);

        let err_over = download_and_validate_pdf(
            &checker,
            &client,
            &format!("{chunked_url}/chunked-over-32m"),
        )
        .await
        .expect_err("chunked > 32 MiB without Content-Length must fail permanently");
        assert!(
            matches!(err_over, PdfFetchError::Permanent(ref m) if m.contains("32 MiB")),
            "unexpected error: {err_over:?}"
        );
    }
}
