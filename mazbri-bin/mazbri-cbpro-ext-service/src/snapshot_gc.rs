use crate::archive_consumer::partition_for;
use anyhow::Result;
use sqlx::{Connection, PgConnection, PgPool};
use std::time::Duration;
use tracing::{debug, info, warn};

/// Equivalent to `GREATEST(expires_at + fallback_grace, updated_at + retention_days) < NOW()`,
/// written as a conjunction so `PostgreSQL` can use `idx_payload_snapshots_expires`.
pub(crate) const DELETE_EXPIRED_SNAPSHOTS_BATCH_SQL: &str = r"
WITH doomed AS (
    SELECT scope_key, product_id, biz_fingerprint
    FROM mazbri_cbpro.payload_snapshots
    WHERE expires_at < NOW() - make_interval(secs => $1)
      AND updated_at < NOW() - make_interval(days => $2)
    ORDER BY expires_at ASC
    LIMIT $3
)
DELETE FROM mazbri_cbpro.payload_snapshots AS target
USING doomed
WHERE target.scope_key = doomed.scope_key
  AND target.product_id = doomed.product_id
  AND target.biz_fingerprint = doomed.biz_fingerprint
";

pub(crate) const EXPIRE_STALE_PENDING_PDF_BATCH_SQL: &str = r"
WITH stale AS (
    SELECT scope_key, product_id, biz_fingerprint
    FROM mazbri_cbpro.payload_snapshots
    WHERE pdf_status = 'pending'
      AND expires_at < NOW() - make_interval(secs => $1)
      AND updated_at < NOW() - make_interval(secs => $1)
    ORDER BY updated_at ASC
    LIMIT $2
)
UPDATE mazbri_cbpro.payload_snapshots AS target
SET pdf_status = 'failed',
    pdf_source_url = NULL,
    pdf_next_retry_at = NULL,
    updated_at = NOW()
FROM stale
WHERE target.scope_key = stale.scope_key
  AND target.product_id = stale.product_id
  AND target.biz_fingerprint = stale.biz_fingerprint
  AND target.pdf_status = 'pending'
";

#[must_use]
pub fn gc_advisory_lock_key() -> i64 {
    i64::from(partition_for(b"mazbri_payload_snapshots_gc", i32::MAX)).max(1)
}

pub struct SnapshotGcWorker {
    db: PgPool,
    fallback_grace_secs: u64,
    snapshot_retention_days: u32,
    gc_interval_secs: u64,
    gc_batch_size: i64,
}

impl SnapshotGcWorker {
    #[must_use]
    pub fn new(
        db: PgPool,
        fallback_grace_secs: u64,
        snapshot_retention_days: u32,
        gc_interval_secs: u64,
        gc_batch_size: i64,
    ) -> Self {
        Self {
            db,
            fallback_grace_secs,
            snapshot_retention_days: snapshot_retention_days.max(1),
            gc_interval_secs: gc_interval_secs.max(1),
            gc_batch_size: gc_batch_size.max(1),
        }
    }

    #[must_use]
    pub fn spawn(self, shutdown: mazbri_service::CancellationToken) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            self.run(shutdown).await;
        })
    }

    async fn run(self, shutdown: mazbri_service::CancellationToken) {
        let lock_key = gc_advisory_lock_key();
        let opts = self.db.connect_options();
        let mut leader_conn: Option<PgConnection> = None;
        let mut leader_owned = false;

        let mut interval = tokio::time::interval(Duration::from_secs(self.gc_interval_secs));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        info!(
            lock_key,
            interval_secs = self.gc_interval_secs,
            batch_size = self.gc_batch_size,
            retention_days = self.snapshot_retention_days,
            "Snapshot GC worker started"
        );

        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                _ = interval.tick() => {
                    match ensure_leader_lock(&opts, &mut leader_conn, &mut leader_owned, lock_key).await {
                        Ok(true) => {
                            if let Err(err) = self.run_gc_cycle(&shutdown).await {
                                warn!(error = %err, "Snapshot GC cycle failed");
                            }
                        }
                        Ok(false) => {
                            debug!(lock_key, "Snapshot GC standby (advisory lock held by peer)");
                        }
                        Err(err) => {
                            warn!(error = %err, "Snapshot GC advisory lock check failed");
                            leader_owned = false;
                            leader_conn = None;
                        }
                    }
                }
            }
        }

        if let Some(mut c) = leader_conn {
            let _ = sqlx::query("SELECT pg_advisory_unlock_all()")
                .execute(&mut c)
                .await;
            let _ = c.close().await;
        }
        info!("Snapshot GC worker stopped");
    }

    async fn run_gc_cycle(&self, shutdown: &mazbri_service::CancellationToken) -> Result<()> {
        let grace_secs = i32::try_from(self.fallback_grace_secs).unwrap_or(i32::MAX);
        let retention_days = i32::try_from(self.snapshot_retention_days).unwrap_or(i32::MAX);
        let mut total_deleted: u64 = 0;
        let mut total_failed: u64 = 0;

        while !shutdown.is_cancelled() {
            let deleted = sqlx::query(DELETE_EXPIRED_SNAPSHOTS_BATCH_SQL)
                .bind(grace_secs)
                .bind(retention_days)
                .bind(self.gc_batch_size)
                .execute(&self.db)
                .await?
                .rows_affected();
            total_deleted = total_deleted.saturating_add(deleted);
            if deleted < u64::try_from(self.gc_batch_size).unwrap_or(u64::MAX) {
                break;
            }
        }

        while !shutdown.is_cancelled() {
            let updated = sqlx::query(EXPIRE_STALE_PENDING_PDF_BATCH_SQL)
                .bind(grace_secs)
                .bind(self.gc_batch_size)
                .execute(&self.db)
                .await?
                .rows_affected();
            total_failed = total_failed.saturating_add(updated);
            if updated < u64::try_from(self.gc_batch_size).unwrap_or(u64::MAX) {
                break;
            }
        }

        if total_deleted > 0 || total_failed > 0 {
            info!(
                deleted_rows = total_deleted,
                expired_pending_pdfs = total_failed,
                "Snapshot GC cycle completed"
            );
        }
        Ok(())
    }
}

async fn ensure_leader_lock(
    opts: &sqlx::postgres::PgConnectOptions,
    conn: &mut Option<PgConnection>,
    owned: &mut bool,
    lock_key: i64,
) -> std::result::Result<bool, sqlx::Error> {
    if conn.is_none() {
        *conn = Some(PgConnection::connect_with(opts).await?);
        *owned = false;
    }
    let Some(c) = conn.as_mut() else {
        return Ok(false);
    };
    let _pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *c)
        .await?;
    if !*owned {
        let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(lock_key)
            .fetch_one(&mut *c)
            .await?;
        *owned = got;
        if got {
            info!(lock_key, "Snapshot GC leader advisory lock acquired");
        }
    }
    Ok(*owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gc_lock_key_is_positive_and_batch_sql_queries_are_bounded() {
        let key = gc_advisory_lock_key();
        assert!(key > 0);
        assert_eq!(key, gc_advisory_lock_key());

        assert!(DELETE_EXPIRED_SNAPSHOTS_BATCH_SQL.contains("LIMIT $3"));
        assert!(DELETE_EXPIRED_SNAPSHOTS_BATCH_SQL.contains("expires_at < NOW()"));
        assert!(DELETE_EXPIRED_SNAPSHOTS_BATCH_SQL.contains("updated_at < NOW()"));

        assert!(EXPIRE_STALE_PENDING_PDF_BATCH_SQL.contains("pdf_status = 'failed'"));
        assert!(EXPIRE_STALE_PENDING_PDF_BATCH_SQL.contains("pdf_source_url = NULL"));
        assert!(EXPIRE_STALE_PENDING_PDF_BATCH_SQL.contains("LIMIT $2"));
    }
}
