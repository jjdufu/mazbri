use crate::audit::{AuditAction, AuditResourceType, AuditService, create_audit_log};
use crate::error::ApiError;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, QueryBuilder, Row};
use uuid::Uuid;
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSubscriptionRequest {
    pub tenant_code: String,
    pub product_code: String,
    pub callback_url: String,
    pub secret_key: String,
    pub retry_policy: Option<serde_json::Value>,
}
#[derive(Debug, Serialize)]
pub struct SubscriptionResponse {
    pub id: Uuid,
    pub tenant_code: String,
    pub tenant_id: String,
    pub product_code: String,
    pub callback_url: String,
    pub is_active: bool,
}
#[derive(Debug, Serialize)]
pub struct DeliveryLogResponse {
    pub id: Uuid,
    pub subscription_id: Uuid,
    pub event_id: String,
    pub callback_url: String,
    pub status: String,
    pub retry_count: i32,
    pub next_retry_at: Option<chrono::DateTime<chrono::Utc>>,
    pub last_response_code: Option<i32>,
    pub last_error: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}
async fn resolve_product_id(pool: &PgPool, code: &str) -> Result<Uuid, ApiError> {
    if let Ok(id) = Uuid::parse_str(code) {
        return Ok(id);
    }
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM products WHERE product_id = $1")
        .bind(code)
        .fetch_optional(pool)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to resolve product: {e}")))?
        .ok_or_else(|| ApiError::not_found("product".to_string(), code.to_string()))
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallbackListQuery {
    #[serde(default)]
    pub q: Option<String>,
    /// JSON array of `{field,op,value}` list filters.
    #[serde(default)]
    pub filters: Option<String>,
    #[serde(default = "default_page")]
    pub page: u32,
    #[serde(default = "default_page_size")]
    pub page_size: u32,
}

fn default_page() -> u32 {
    1
}
fn default_page_size() -> u32 {
    100
}

#[derive(Debug, Serialize)]
pub struct PaginatedSubscriptions {
    pub data: Vec<SubscriptionResponse>,
    pub total: i64,
    pub page: u32,
    pub page_size: u32,
}

#[derive(Debug, Serialize)]
pub struct PaginatedDeliveries {
    pub data: Vec<DeliveryLogResponse>,
    pub total: i64,
    pub page: u32,
    pub page_size: u32,
}

/// 与 `mazbri_callback::{MAX_CALLBACK_RETRIES, MIN_BACKOFF_MULTIPLIER, MAX_BACKOFF_MULTIPLIER}` 对齐。
pub const MAX_CALLBACK_RETRIES: i64 = 10;
pub const MIN_BACKOFF_MULTIPLIER: f64 = 1.0;
pub const MAX_BACKOFF_MULTIPLIER: f64 = 10.0;
const MIN_CALLBACK_SECRET_LEN: usize = 16;
const MAX_CALLBACK_SECRET_LEN: usize = 255;

/// 校验回调订阅密钥明文：
/// - 显式拒绝以 `"enc:"`（大小写无关）开头的输入，阻断外部回调 HMAC 预言机；
/// - 拒绝控制字符；
/// - 长度限定为 `16..=255` 字节。
///
/// # Errors
///
/// 密钥不符合长度或格式要求时返回 `400 Validation`。
pub fn validate_callback_secret_key(raw: &str) -> Result<&str, ApiError> {
    if raw
        .as_bytes()
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"enc:"))
    {
        return Err(ApiError::validation(
            "secret_key 不能以 'enc:' 前缀开头".to_string(),
        ));
    }
    if raw.chars().any(char::is_control) {
        return Err(ApiError::validation(
            "secret_key 不能包含控制字符".to_string(),
        ));
    }
    if !(MIN_CALLBACK_SECRET_LEN..=MAX_CALLBACK_SECRET_LEN).contains(&raw.len()) {
        return Err(ApiError::validation(format!(
            "secret_key 长度必须在 {MIN_CALLBACK_SECRET_LEN} 到 {MAX_CALLBACK_SECRET_LEN} 字节之间"
        )));
    }
    Ok(raw)
}

fn encrypt_callback_secret(
    sub_id: Uuid,
    plaintext: &str,
    keyring: &mazbri_core::crypto::supplier_secrets::RootMaterialKeyring,
) -> Result<String, ApiError> {
    mazbri_core::crypto::supplier_secrets::encrypt_secret_with_alg_and_aad(
        plaintext,
        keyring,
        mazbri_core::crypto::AlgorithmId::Aes256Gcm,
        mazbri_callback::CALLBACK_SECRET_AAD_OWNER_KIND,
        &sub_id.to_string(),
        mazbri_callback::CALLBACK_SECRET_AAD_FIELD_NAME,
    )
    .map_err(|e| ApiError::internal(format!("Failed to encrypt callback secret_key: {e}")))
}

/// 幂等回填存量明文 `callback_subscriptions.secret_key` 为绑定记录级 AAD 的 `enc:v3:` 密文。
///
/// # Errors
///
/// 数据库读写或密钥加密失败时返回错误。
pub async fn backfill_plaintext_subscription_secrets(
    pool: &PgPool,
    keyring: &mazbri_core::crypto::supplier_secrets::RootMaterialKeyring,
) -> Result<u64, ApiError> {
    let mut migrated = 0_u64;
    loop {
        let rows: Vec<(Uuid, String)> = sqlx::query_as(
            r"
            SELECT id, secret_key
            FROM mazbri_platform.callback_subscriptions
            WHERE secret_key NOT LIKE 'enc:v3:%'
            ORDER BY id ASC
            LIMIT 500
            ",
        )
        .fetch_all(pool)
        .await
        .map_err(|e| {
            ApiError::internal(format!("Failed to scan plaintext callback secrets: {e}"))
        })?;

        if rows.is_empty() {
            break;
        }
        let batch_len = rows.len();
        let mut updated_in_batch = 0_u64;
        for (id, raw_secret) in rows {
            if raw_secret
                .as_bytes()
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"enc:"))
            {
                tracing::warn!(
                    subscription_id = %id,
                    "Skipping callback_subscriptions row with unknown legacy enc: prefix during backfill"
                );
                continue;
            }
            let encrypted = encrypt_callback_secret(id, &raw_secret, keyring)?;
            let res = sqlx::query(
                r"
                UPDATE mazbri_platform.callback_subscriptions
                SET secret_key = $2, updated_at = NOW()
                WHERE id = $1 AND secret_key = $3
                ",
            )
            .bind(id)
            .bind(&encrypted)
            .bind(&raw_secret)
            .execute(pool)
            .await
            .map_err(|e| {
                ApiError::internal(format!(
                    "Failed to backfill encrypted secret for subscription {id}: {e}"
                ))
            })?;
            updated_in_batch += res.rows_affected();
        }
        migrated += updated_in_batch;
        if batch_len < 500 || updated_in_batch == 0 {
            break;
        }
    }
    Ok(migrated)
}

pub(crate) fn validate_retry_policy(
    raw: Option<serde_json::Value>,
) -> Result<serde_json::Value, ApiError> {
    let Some(policy) = raw else {
        return Ok(serde_json::json!({
            "max_retries": 5,
            "backoff_multiplier": 2.0,
        }));
    };
    let Some(obj) = policy.as_object() else {
        return Err(ApiError::validation(
            "retry_policy 必须为 JSON 对象".to_string(),
        ));
    };
    let max_retries = match obj.get("max_retries") {
        Some(v) => v.as_i64().ok_or_else(|| {
            ApiError::validation("retry_policy.max_retries 必须为整数".to_string())
        })?,
        None => 5,
    };
    if !(0..=MAX_CALLBACK_RETRIES).contains(&max_retries) {
        return Err(ApiError::validation(format!(
            "retry_policy.max_retries 必须在 0 到 {MAX_CALLBACK_RETRIES} 之间"
        )));
    }
    let backoff_multiplier = match obj.get("backoff_multiplier") {
        Some(v) => v.as_f64().ok_or_else(|| {
            ApiError::validation("retry_policy.backoff_multiplier 必须为数值".to_string())
        })?,
        None => 2.0,
    };
    if !backoff_multiplier.is_finite()
        || !(MIN_BACKOFF_MULTIPLIER..=MAX_BACKOFF_MULTIPLIER).contains(&backoff_multiplier)
    {
        return Err(ApiError::validation(format!(
            "retry_policy.backoff_multiplier 必须在 {MIN_BACKOFF_MULTIPLIER:.1} 到 {MAX_BACKOFF_MULTIPLIER:.1} 之间"
        )));
    }
    Ok(serde_json::json!({
        "max_retries": max_retries,
        "backoff_multiplier": backoff_multiplier,
    }))
}

fn push_subscription_scope(
    builder: &mut QueryBuilder<sqlx::Postgres>,
    pattern: Option<&str>,
    filters: &[crate::list_query::ValidatedFilter],
) -> Result<(), crate::list_query::ListQueryError> {
    if let Some(p) = pattern {
        let pat = p.to_string();
        builder.push(" AND (t.tenant_code ILIKE ");
        builder.push_bind(pat.clone());
        builder.push(" ESCAPE '\\' OR t.tenant_id ILIKE ");
        builder.push_bind(pat.clone());
        builder.push(" ESCAPE '\\' OR p.product_id ILIKE ");
        builder.push_bind(pat.clone());
        builder.push(" ESCAPE '\\' OR s.callback_url ILIKE ");
        builder.push_bind(pat);
        builder.push(" ESCAPE '\\')");
    }
    crate::list_query::apply_pg_filters(builder, filters)
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_subscriptions(
    pool: &PgPool,
    q: Option<&str>,
    filters_json: Option<&str>,
    page: u32,
    page_size: u32,
) -> Result<PaginatedSubscriptions, ApiError> {
    let page = page.max(1);
    let page_size = page_size.clamp(1, 500);
    let offset = mazbri_core::validation::limits::pagination_offset_i64(page, page_size);
    let limit = i64::from(page_size);
    let pattern = q
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(mazbri_core::config::contains_ilike_pattern);
    let filters = crate::list_query::parse_and_validate_filters(
        filters_json,
        &crate::list_query::callback_subscriptions_catalog(),
    )
    .map_err(|e| ApiError::validation(e.message))?;

    let mut count_builder: QueryBuilder<_> = QueryBuilder::new(
        "SELECT COUNT(*) \
         FROM mazbri_platform.callback_subscriptions s \
         JOIN tenants t ON s.tenant_id = t.id \
         JOIN products p ON s.product_id = p.id WHERE 1=1",
    );
    push_subscription_scope(&mut count_builder, pattern.as_deref(), &filters)
        .map_err(|e| ApiError::validation(e.message))?;
    let total: i64 = count_builder
        .build()
        .fetch_one(pool)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to count subscriptions: {e}")))?
        .get(0);

    let mut list_builder: QueryBuilder<_> = QueryBuilder::new(
        "SELECT s.id, t.tenant_code, t.tenant_id, p.product_id as product_code, s.callback_url, s.is_active \
         FROM mazbri_platform.callback_subscriptions s \
         JOIN tenants t ON s.tenant_id = t.id \
         JOIN products p ON s.product_id = p.id WHERE 1=1",
    );
    push_subscription_scope(&mut list_builder, pattern.as_deref(), &filters)
        .map_err(|e| ApiError::validation(e.message))?;
    list_builder.push(" ORDER BY s.id DESC LIMIT ");
    list_builder.push_bind(limit);
    list_builder.push(" OFFSET ");
    list_builder.push_bind(offset);
    let rows = list_builder
        .build()
        .fetch_all(pool)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to list subscriptions: {e}")))?;

    let data = rows
        .into_iter()
        .map(|row| SubscriptionResponse {
            id: row.get("id"),
            tenant_code: row.get("tenant_code"),
            tenant_id: row.get("tenant_id"),
            product_code: row.get("product_code"),
            callback_url: row.get("callback_url"),
            is_active: row.get("is_active"),
        })
        .collect();
    Ok(PaginatedSubscriptions {
        data,
        total,
        page,
        page_size,
    })
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn create_subscription(
    pool: &PgPool,
    audit: &AuditService,
    ssrf: &mazbri_upstream_runtime::SsrfChecker,
    keyring: &mazbri_core::crypto::supplier_secrets::RootMaterialKeyring,
    req: CreateSubscriptionRequest,
    user_id: Uuid,
    client_ip: Option<String>,
) -> Result<SubscriptionResponse, ApiError> {
    let trimmed_url = req.callback_url.trim();
    let parsed_url = url::Url::parse(trimmed_url)
        .map_err(|e| ApiError::validation(format!("callback_url 格式非法: {e}")))?;
    if !matches!(parsed_url.scheme(), "http" | "https") || parsed_url.host_str().is_none() {
        return Err(ApiError::validation(
            "callback_url 必须使用 http 或 https 协议".to_string(),
        ));
    }
    let validated_secret = validate_callback_secret_key(&req.secret_key)?;
    crate::services::ssrf::validate_public_http_url(ssrf, trimmed_url)
        .await
        .map_err(ApiError::validation)?;
    let retry_policy = validate_retry_policy(req.retry_policy)?;
    let tenant_id = crate::services::tenant::resolve_tenant_id(pool, &req.tenant_code).await?;
    let product_id = resolve_product_id(pool, &req.product_code).await?;
    let sub_id = Uuid::now_v7();
    let encrypted_secret = encrypt_callback_secret(sub_id, validated_secret, keyring)?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| ApiError::internal(format!("Failed to start transaction: {e}")))?;
    let row = sqlx::query(
            r"
        WITH inserted AS (
            INSERT INTO mazbri_platform.callback_subscriptions (id, tenant_id, product_id, callback_url, secret_key, retry_policy)
            VALUES ($1, $2, $3, $4, $5, $6)
            RETURNING id, tenant_id, product_id, callback_url, is_active
        )
        SELECT i.id, t.tenant_code, t.tenant_id, p.product_id as product_code, i.callback_url, i.is_active
        FROM inserted i
        JOIN tenants t ON i.tenant_id = t.id
        JOIN products p ON i.product_id = p.id
        ",
        )
        .bind(sub_id)
        .bind(tenant_id)
        .bind(product_id)
        .bind(trimmed_url)
        .bind(encrypted_secret)
        .bind(retry_policy)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| ApiError::internal(
            format!("Failed to create subscription: {e}"),
        ))?;
    mazbri_core::config_watch::bump_config_version(
        &mut *tx,
        mazbri_core::config_watch::CALLBACK_SUBSCRIPTION_VERSION_KEY,
    )
    .await
    .map_err(|e| {
        ApiError::internal(format!(
            "Failed to bump callback_subscription_version: {e}"
        ))
    })?;
    tx.commit()
        .await
        .map_err(|e| ApiError::internal(format!("Failed to commit subscription create: {e}")))?;
    if let Err(error) = mazbri_core::config_watch::notify_config_changed(
        pool,
        mazbri_core::config_watch::CALLBACK_SUBSCRIPTION_VERSION_KEY,
    )
    .await
    {
        tracing::warn!(
            error = %error,
            "Failed to notify callback_subscription_version after subscription create (will converge via version polling)"
        );
    }
    let resp = SubscriptionResponse {
        id: row.get("id"),
        tenant_code: row.get("tenant_code"),
        tenant_id: row.get("tenant_id"),
        product_code: row.get("product_code"),
        callback_url: row.get("callback_url"),
        is_active: row.get("is_active"),
    };
    audit.log(create_audit_log(
        user_id,
        AuditAction::CallbackSubscriptionCreate,
        AuditResourceType::Callback,
        resp.id.to_string(),
        serde_json::json!(
            { "tenant_code" : resp.tenant_code, "product_code" : resp
            .product_code, "callback_url" : resp.callback_url, }
        ),
        client_ip,
    ));
    Ok(resp)
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn delete_subscription(
    pool: &PgPool,
    audit: &AuditService,
    id: Uuid,
    user_id: Uuid,
    _username: &str,
    client_ip: Option<String>,
) -> Result<(), ApiError> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| ApiError::internal(format!("Failed to start transaction: {e}")))?;
    let has_deliveries: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM mazbri_platform.callback_delivery_logs WHERE subscription_id = $1)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| ApiError::internal(format!("Failed to check callback deliveries: {e}")))?;

    let rows_affected = if has_deliveries {
        sqlx::query(
            "UPDATE mazbri_platform.callback_subscriptions \
             SET is_active = false, updated_at = NOW() \
             WHERE id = $1 AND is_active = true",
        )
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to deactivate subscription: {e}")))?
        .rows_affected()
    } else {
        sqlx::query("DELETE FROM mazbri_platform.callback_subscriptions WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(|e| ApiError::internal(format!("Failed to delete subscription: {e}")))?
            .rows_affected()
    };
    if rows_affected == 0 {
        return Err(ApiError::not_found(
            "subscription".to_string(),
            id.to_string(),
        ));
    }
    mazbri_core::config_watch::bump_config_version(
        &mut *tx,
        mazbri_core::config_watch::CALLBACK_SUBSCRIPTION_VERSION_KEY,
    )
    .await
    .map_err(|e| {
        ApiError::internal(format!(
            "Failed to bump callback_subscription_version: {e}"
        ))
    })?;
    tx.commit()
        .await
        .map_err(|e| ApiError::internal(format!("Failed to commit subscription delete: {e}")))?;
    if let Err(error) = mazbri_core::config_watch::notify_config_changed(
        pool,
        mazbri_core::config_watch::CALLBACK_SUBSCRIPTION_VERSION_KEY,
    )
    .await
    {
        tracing::warn!(
            error = %error,
            "Failed to notify callback_subscription_version after subscription delete (will converge via version polling)"
        );
    }
    audit.log(create_audit_log(
        user_id,
        AuditAction::CallbackSubscriptionDelete,
        AuditResourceType::Callback,
        id.to_string(),
        serde_json::json!({ "action" : if has_deliveries { "deactivate" } else { "delete" } }),
        client_ip,
    ));
    Ok(())
}
fn push_delivery_scope(
    builder: &mut QueryBuilder<sqlx::Postgres>,
    pattern: Option<&str>,
    filters: &[crate::list_query::ValidatedFilter],
) -> Result<(), crate::list_query::ListQueryError> {
    if let Some(p) = pattern {
        let pat = p.to_string();
        builder.push(" AND (d.event_id ILIKE ");
        builder.push_bind(pat.clone());
        builder.push(" ESCAPE '\\' OR s.callback_url ILIKE ");
        builder.push_bind(pat.clone());
        builder.push(" ESCAPE '\\' OR d.status ILIKE ");
        builder.push_bind(pat.clone());
        builder.push(" ESCAPE '\\' OR COALESCE(d.last_error, '') ILIKE ");
        builder.push_bind(pat);
        builder.push(" ESCAPE '\\')");
    }
    crate::list_query::apply_pg_filters(builder, filters)
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_delivery_logs(
    pool: &PgPool,
    q: Option<&str>,
    filters_json: Option<&str>,
    page: u32,
    page_size: u32,
) -> Result<PaginatedDeliveries, ApiError> {
    let page = page.max(1);
    let page_size = page_size.clamp(1, 500);
    let offset = mazbri_core::validation::limits::pagination_offset_i64(page, page_size);
    let limit = i64::from(page_size);
    let pattern = q
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(mazbri_core::config::contains_ilike_pattern);
    let filters = crate::list_query::parse_and_validate_filters(
        filters_json,
        &crate::list_query::callback_deliveries_catalog(),
    )
    .map_err(|e| ApiError::validation(e.message))?;

    let mut count_builder: QueryBuilder<_> = QueryBuilder::new(
        "SELECT COUNT(*) \
         FROM mazbri_platform.callback_delivery_logs d \
         JOIN mazbri_platform.callback_subscriptions s ON s.id = d.subscription_id WHERE 1=1",
    );
    push_delivery_scope(&mut count_builder, pattern.as_deref(), &filters)
        .map_err(|e| ApiError::validation(e.message))?;
    let total: i64 = count_builder
        .build()
        .fetch_one(pool)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to count callback deliveries: {e}")))?
        .get(0);

    let mut list_builder: QueryBuilder<_> = QueryBuilder::new(
        "SELECT \
            d.id, d.subscription_id, d.event_id, s.callback_url, d.status, \
            d.retry_count, d.next_retry_at, d.last_response_code, d.last_error, \
            d.created_at, d.updated_at \
         FROM mazbri_platform.callback_delivery_logs d \
         JOIN mazbri_platform.callback_subscriptions s ON s.id = d.subscription_id WHERE 1=1",
    );
    push_delivery_scope(&mut list_builder, pattern.as_deref(), &filters)
        .map_err(|e| ApiError::validation(e.message))?;
    list_builder.push(" ORDER BY d.created_at DESC LIMIT ");
    list_builder.push_bind(limit);
    list_builder.push(" OFFSET ");
    list_builder.push_bind(offset);
    let rows = list_builder
        .build()
        .fetch_all(pool)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to list callback deliveries: {e}")))?;

    let data = rows
        .into_iter()
        .map(|row| DeliveryLogResponse {
            id: row.get("id"),
            subscription_id: row.get("subscription_id"),
            event_id: row.get("event_id"),
            callback_url: row.get("callback_url"),
            status: row.get("status"),
            retry_count: row.get("retry_count"),
            next_retry_at: row.get("next_retry_at"),
            last_response_code: row.get("last_response_code"),
            last_error: row.get("last_error"),
            created_at: row.get("created_at"),
            updated_at: row.get("updated_at"),
        })
        .collect();
    Ok(PaginatedDeliveries {
        data,
        total,
        page,
        page_size,
    })
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn retry_delivery(pool: &PgPool, id: Uuid) -> Result<(), ApiError> {
    let result = sqlx::query(
        r"
        UPDATE mazbri_platform.callback_delivery_logs
        SET status = 'retrying',
            next_retry_at = NOW(),
            locked_at = NULL,
            last_error = NULL,
            updated_at = NOW()
        WHERE id = $1
          AND (
              status IN ('failed', 'abandoned', 'retrying', 'pending')
              OR (status = 'processing' AND locked_at < NOW() - INTERVAL '5 minutes')
          )
        ",
    )
    .bind(id)
    .execute(pool)
    .await
    .map_err(|e| ApiError::internal(format!("Failed to retry callback delivery: {e}")))?;
    if result.rows_affected() == 0 {
        return Err(ApiError::not_found(
            "callback_delivery".to_string(),
            id.to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_retry_policy_enforces_bounds() {
        let default_pol = validate_retry_policy(None).expect("default policy");
        assert_eq!(default_pol["max_retries"], 5);

        assert!(
            validate_retry_policy(Some(serde_json::json!({
                "max_retries": 10,
                "backoff_multiplier": 1.0
            })))
            .is_ok()
        );
        assert!(
            validate_retry_policy(Some(serde_json::json!({
                "max_retries": 11,
                "backoff_multiplier": 2.0
            })))
            .is_err()
        );
        assert!(
            validate_retry_policy(Some(serde_json::json!({
                "max_retries": -1,
                "backoff_multiplier": 2.0
            })))
            .is_err()
        );
        assert!(
            validate_retry_policy(Some(serde_json::json!({
                "max_retries": 3,
                "backoff_multiplier": 0.5
            })))
            .is_err()
        );
        assert!(
            validate_retry_policy(Some(serde_json::json!({
                "max_retries": 3,
                "backoff_multiplier": 10.5
            })))
            .is_err()
        );
    }

    #[test]
    fn validate_callback_secret_rejects_enc_prefix_control_chars_and_bad_lengths() {
        assert!(validate_callback_secret_key("enc:v3:k1:aes-256-gcm:AAAA").is_err());
        assert!(validate_callback_secret_key("ENC:v3:k1:aes-256-gcm:AAAA").is_err());
        assert!(validate_callback_secret_key("EnC:something-long-enough-12345").is_err());
        assert!(validate_callback_secret_key("short_15_bytes!").is_err());
        assert!(validate_callback_secret_key(&"a".repeat(256)).is_err());
        assert!(validate_callback_secret_key("valid-prefix-with\nnewline-123").is_err());
        assert!(validate_callback_secret_key("valid-prefix-with\0null-12345").is_err());

        let valid_16 = "0123456789abcdef";
        assert_eq!(
            validate_callback_secret_key(valid_16).expect("16B ok"),
            valid_16
        );
        let valid_200 = "k".repeat(200);
        assert_eq!(
            validate_callback_secret_key(&valid_200).expect("200B ok"),
            valid_200.as_str()
        );
    }

    #[test]
    fn encrypt_callback_secret_binds_subscription_id_aad_and_roundtrips_200_byte_secret() {
        use mazbri_core::crypto::supplier_secrets::{
            RootMaterialKeyring, decrypt_secret_with_aad, is_encrypted_secret,
        };

        let kr = RootMaterialKeyring::from_raw_keys(
            Some("v1".into()),
            true,
            [("v1".into(), [0x77u8; 32])],
        )
        .expect("keyring");
        let sub_id = Uuid::now_v7();
        let secret = "S".repeat(200);
        let ciphertext = encrypt_callback_secret(sub_id, &secret, &kr).expect("encrypt");
        assert!(is_encrypted_secret(&ciphertext));
        assert!(ciphertext.len() > 255);

        let decrypted = decrypt_secret_with_aad(
            &ciphertext,
            &kr,
            mazbri_callback::CALLBACK_SECRET_AAD_OWNER_KIND,
            &sub_id.to_string(),
            mazbri_callback::CALLBACK_SECRET_AAD_FIELD_NAME,
        )
        .expect("decrypt with matching sub_id");
        assert_eq!(decrypted, secret);

        let other_id = Uuid::now_v7();
        assert!(
            decrypt_secret_with_aad(
                &ciphertext,
                &kr,
                mazbri_callback::CALLBACK_SECRET_AAD_OWNER_KIND,
                &other_id.to_string(),
                mazbri_callback::CALLBACK_SECRET_AAD_FIELD_NAME,
            )
            .is_err(),
            "AAD must bind ciphertext to subscription id"
        );
    }
}
