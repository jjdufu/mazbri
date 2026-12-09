use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool};
use std::collections::HashMap;
use uuid::Uuid;

#[derive(Debug, FromRow, Serialize, Deserialize)]
pub struct CallbackSubscription {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub product_id: Uuid,
    pub callback_url: String,
    pub secret_key: String,
    pub retry_policy: serde_json::Value,
    pub is_active: bool,
}

#[derive(Debug, FromRow, Serialize, Deserialize)]
pub struct CallbackDeliveryLog {
    pub id: Uuid,
    pub subscription_id: Uuid,
    pub event_id: String,
    pub payload: serde_json::Value,
    pub status: String,
    pub retry_count: i32,
    pub next_retry_at: Option<DateTime<Utc>>,
    pub locked_at: Option<DateTime<Utc>>,
    pub lease_seq: i64,
    pub last_response_code: Option<i32>,
    pub last_error: Option<String>,
}

/// Claimed delivery task with prefetched subscription columns (single JOIN query, no N+1).
#[derive(Debug, FromRow, Serialize, Deserialize)]
pub struct ClaimedCallbackTask {
    pub id: Uuid,
    pub subscription_id: Uuid,
    pub event_id: String,
    pub payload: serde_json::Value,
    pub status: String,
    pub retry_count: i32,
    pub next_retry_at: Option<DateTime<Utc>>,
    pub locked_at: Option<DateTime<Utc>>,
    pub lease_seq: i64,
    pub last_response_code: Option<i32>,
    pub last_error: Option<String>,
    pub sub_tenant_id: Option<Uuid>,
    pub sub_product_id: Option<Uuid>,
    pub sub_callback_url: Option<String>,
    pub sub_secret_key: Option<String>,
    pub sub_retry_policy: Option<serde_json::Value>,
    pub sub_is_active: Option<bool>,
}

impl ClaimedCallbackTask {
    /// Extracts the prefetched active subscription, returning `None` if deleted or inactive.
    #[must_use]
    pub fn into_parts(self) -> (CallbackDeliveryLog, Option<CallbackSubscription>) {
        let sub = match (
            self.sub_tenant_id,
            self.sub_product_id,
            self.sub_callback_url,
            self.sub_secret_key,
            self.sub_retry_policy,
            self.sub_is_active,
        ) {
            (
                Some(tenant_id),
                Some(product_id),
                Some(callback_url),
                Some(secret_key),
                Some(retry_policy),
                Some(true),
            ) => Some(CallbackSubscription {
                id: self.subscription_id,
                tenant_id,
                product_id,
                callback_url,
                secret_key,
                retry_policy,
                is_active: true,
            }),
            _ => None,
        };
        let log = CallbackDeliveryLog {
            id: self.id,
            subscription_id: self.subscription_id,
            event_id: self.event_id,
            payload: self.payload,
            status: self.status,
            retry_count: self.retry_count,
            next_retry_at: self.next_retry_at,
            locked_at: self.locked_at,
            lease_seq: self.lease_seq,
            last_response_code: self.last_response_code,
            last_error: self.last_error,
        };
        (log, sub)
    }
}

pub(crate) const FETCH_PENDING_TASKS_SQL: &str = r"
WITH picked AS (
    SELECT id
    FROM mazbri_platform.callback_delivery_logs
    WHERE (status IN ('pending', 'retrying') AND next_retry_at <= NOW())
       OR (status = 'processing' AND locked_at < NOW() - INTERVAL '5 minutes')
    ORDER BY COALESCE(next_retry_at, locked_at) ASC
    LIMIT $1
    FOR UPDATE SKIP LOCKED
),
claimed AS (
    UPDATE mazbri_platform.callback_delivery_logs d
    SET status = 'processing',
        locked_at = NOW(),
        lease_seq = d.lease_seq + 1,
        updated_at = NOW()
    FROM picked
    WHERE d.id = picked.id
    RETURNING d.id, d.subscription_id, d.event_id, d.payload, d.status, d.retry_count,
              d.next_retry_at, d.locked_at, d.lease_seq, d.last_response_code, d.last_error
)
SELECT c.id, c.subscription_id, c.event_id, c.payload, c.status, c.retry_count,
       c.next_retry_at, c.locked_at, c.lease_seq, c.last_response_code, c.last_error,
       s.tenant_id AS sub_tenant_id,
       s.product_id AS sub_product_id,
       s.callback_url AS sub_callback_url,
       s.secret_key AS sub_secret_key,
       s.retry_policy AS sub_retry_policy,
       s.is_active AS sub_is_active
FROM claimed c
LEFT JOIN mazbri_platform.callback_subscriptions s ON s.id = c.subscription_id
";

pub(crate) const UPDATE_DELIVERY_STATUS_FENCED_SQL: &str = r"
UPDATE mazbri_platform.callback_delivery_logs
SET status = $2,
    retry_count = $3,
    next_retry_at = $4,
    locked_at = NULL,
    last_response_code = $5,
    last_error = $6,
    updated_at = NOW()
WHERE id = $1
  AND status = 'processing'
  AND lease_seq = $7
";

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn find_active_subscription(
    pool: &PgPool,
    tenant_id: Uuid,
    product_id: Uuid,
) -> sqlx::Result<Option<CallbackSubscription>> {
    sqlx::query_as::<_, CallbackSubscription>(
        r"
        SELECT id, tenant_id, product_id, callback_url, secret_key, retry_policy, is_active
        FROM mazbri_platform.callback_subscriptions
        WHERE tenant_id = $1 AND product_id = $2 AND is_active = true
        ORDER BY created_at DESC
        LIMIT 1
        ",
    )
    .bind(tenant_id)
    .bind(product_id)
    .fetch_optional(pool)
    .await
}

/// 一次性加载全部活跃回调订阅映射 `(tenant_id, product_id) -> subscription_id`。
/// 同一 `(tenant_id, product_id)` 存在多条活跃记录时，取 `created_at DESC NULLS LAST, id DESC` 最新一条。
///
/// # Errors
///
/// 数据库查询失败时返回错误。
pub async fn list_active_subscription_ids(
    pool: &PgPool,
) -> sqlx::Result<HashMap<(Uuid, Uuid), Uuid>> {
    let rows: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        r"
        SELECT DISTINCT ON (tenant_id, product_id)
            tenant_id, product_id, id
        FROM mazbri_platform.callback_subscriptions
        WHERE is_active = true
        ORDER BY tenant_id, product_id, created_at DESC NULLS LAST, id DESC
        ",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(tenant_id, product_id, id)| ((tenant_id, product_id), id))
        .collect())
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn enqueue_callback(
    pool: &PgPool,
    subscription_id: Uuid,
    event_id: &str,
    payload: &serde_json::Value,
) -> sqlx::Result<Uuid> {
    let row: (Uuid,) = sqlx::query_as(
        r"
        INSERT INTO mazbri_platform.callback_delivery_logs (subscription_id, event_id, payload, status, next_retry_at)
        VALUES ($1, $2, $3, 'pending', NOW())
        RETURNING id
        ",
    )
    .bind(subscription_id)
    .bind(event_id)
    .bind(payload)
    .fetch_one(pool)
    .await?;
    Ok(row.0)
}

/// Claims due `'pending'` / `'retrying'` tasks as well as stale `'processing'` tasks
/// whose lease (`locked_at`) expired over 5 minutes ago, incrementing `lease_seq`
/// and prefetching subscriptions in the same query.
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn fetch_pending_tasks(
    pool: &PgPool,
    limit: i64,
) -> sqlx::Result<Vec<ClaimedCallbackTask>> {
    sqlx::query_as::<_, ClaimedCallbackTask>(FETCH_PENDING_TASKS_SQL)
        .bind(limit)
        .fetch_all(pool)
        .await
}

#[derive(Debug, Clone, Copy)]
pub struct DeliveryStatusUpdate<'a> {
    pub id: Uuid,
    pub lease_seq: i64,
    pub status: &'a str,
    pub retry_count: i32,
    pub next_retry_at: Option<DateTime<Utc>>,
    pub response_code: Option<i32>,
    pub error: Option<&'a str>,
}

/// Updates callback delivery status fenced by `(status = 'processing', lease_seq)`.
/// Returns `Ok(true)` if the row was updated, or `Ok(false)` if another worker already reclaimed the lease.
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_delivery_status(
    pool: &PgPool,
    update: DeliveryStatusUpdate<'_>,
) -> sqlx::Result<bool> {
    let res = sqlx::query(UPDATE_DELIVERY_STATUS_FENCED_SQL)
        .bind(update.id)
        .bind(update.status)
        .bind(update.retry_count)
        .bind(update.next_retry_at)
        .bind(update.response_code)
        .bind(update.error)
        .bind(update.lease_seq)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::{FETCH_PENDING_TASKS_SQL, UPDATE_DELIVERY_STATUS_FENCED_SQL};

    #[test]
    fn callback_queries_reclaim_stale_processing_prefetch_sub_and_fence_on_lease_seq() {
        assert!(FETCH_PENDING_TASKS_SQL.contains("status = 'processing'"));
        assert!(FETCH_PENDING_TASKS_SQL.contains("locked_at < NOW() - INTERVAL '5 minutes'"));
        assert!(FETCH_PENDING_TASKS_SQL.contains("lease_seq = d.lease_seq + 1"));
        assert!(
            FETCH_PENDING_TASKS_SQL.contains("LEFT JOIN mazbri_platform.callback_subscriptions")
        );
        assert!(UPDATE_DELIVERY_STATUS_FENCED_SQL.contains("AND status = 'processing'"));
        assert!(UPDATE_DELIVERY_STATUS_FENCED_SQL.contains("AND lease_seq = $7"));
    }
}
