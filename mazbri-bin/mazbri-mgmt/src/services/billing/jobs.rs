use super::{
    AnalyticsHttpClient, BillGenerationSummary, BillingAdjustmentListResponse, BillingError,
    DateTime, Decimal, FromStr, PgPool, ReconciliationAuditResult,
    ReconciliationDiscrepancyListResponse, StatusCode, UpstreamBillScope, Utc, error,
    floor_to_utc_hour, generate_upstream_bill, repo, sync_upstream_cost_settlements,
    validate_limit,
};
use mazbri_core::net::ssrf::SsrfChecker;
use mazbri_core::num::SaturatingFrom;
use std::sync::Arc;
use tracing::{info, warn};

const RECON_ROLLUP_COUNT_ALL_SQL: &str = "SELECT COALESCE(SUM(billable_call_count), 0)::BIGINT
     FROM (
         SELECT billable_call_count FROM usage_hourly_rollup
         WHERE bucket_hour >= $1 AND bucket_hour < $2 AND billable_call_count > 0
         UNION ALL
         SELECT billable_call_count FROM usage_rollup_delta
         WHERE bucket_hour >= $1 AND bucket_hour < $2 AND billable_call_count > 0
     ) combined";

const RECON_ROLLUP_COUNT_BY_TENANT_SQL: &str =
    "SELECT COALESCE(SUM(billable_call_count), 0)::BIGINT
     FROM (
         SELECT billable_call_count FROM usage_hourly_rollup
         WHERE tenant_id = $3 AND bucket_hour >= $1 AND bucket_hour < $2 AND billable_call_count > 0
         UNION ALL
         SELECT billable_call_count FROM usage_rollup_delta
         WHERE tenant_id = $3 AND bucket_hour >= $1 AND bucket_hour < $2 AND billable_call_count > 0
     ) combined";

const RECON_ROLLUP_COUNT_BY_PRODUCT_SQL: &str = "SELECT COALESCE(SUM(billable_call_count), 0)::BIGINT
     FROM (
         SELECT billable_call_count FROM usage_hourly_rollup
         WHERE bucket_hour >= $1 AND bucket_hour < $2 AND billable_call_count > 0 AND product_id = $3
         UNION ALL
         SELECT billable_call_count FROM usage_rollup_delta
         WHERE bucket_hour >= $1 AND bucket_hour < $2 AND billable_call_count > 0 AND product_id = $3
     ) combined";

const RECON_ROLLUP_COUNT_BY_TENANT_PRODUCT_SQL: &str =
    "SELECT COALESCE(SUM(billable_call_count), 0)::BIGINT
     FROM (
         SELECT billable_call_count FROM usage_hourly_rollup
         WHERE tenant_id = $3 AND bucket_hour >= $1 AND bucket_hour < $2 AND billable_call_count > 0 AND product_id = $4
         UNION ALL
         SELECT billable_call_count FROM usage_rollup_delta
         WHERE tenant_id = $3 AND bucket_hour >= $1 AND bucket_hour < $2 AND billable_call_count > 0 AND product_id = $4
     ) combined";

async fn count_reconciliation_usage(
    billing_db: &PgPool,
    day_start: DateTime<Utc>,
    day_end: DateTime<Utc>,
    tenant_filter: Option<uuid::Uuid>,
    product_filter: Option<&str>,
) -> Result<i64, BillingError> {
    if day_start >= day_end {
        return Err(BillingError::Validation(
            "对账窗口起点必须早于终点".to_string(),
        ));
    }
    if !mazbri_billing::rollup::is_utc_hour_aligned(day_start)
        || !mazbri_billing::rollup::is_utc_hour_aligned(day_end)
    {
        return Err(BillingError::Validation(
            "对账窗口起止时间必须为 UTC 整点边界".to_string(),
        ));
    }
    let query_res: Result<i64, sqlx::Error> = match (tenant_filter, product_filter) {
        (None, None) => {
            sqlx::query_scalar(RECON_ROLLUP_COUNT_ALL_SQL)
                .bind(day_start)
                .bind(day_end)
                .fetch_one(billing_db)
                .await
        }
        (Some(tid), None) => {
            sqlx::query_scalar(RECON_ROLLUP_COUNT_BY_TENANT_SQL)
                .bind(day_start)
                .bind(day_end)
                .bind(tid)
                .fetch_one(billing_db)
                .await
        }
        (None, Some(pid)) => {
            sqlx::query_scalar(RECON_ROLLUP_COUNT_BY_PRODUCT_SQL)
                .bind(day_start)
                .bind(day_end)
                .bind(pid)
                .fetch_one(billing_db)
                .await
        }
        (Some(tid), Some(pid)) => {
            sqlx::query_scalar(RECON_ROLLUP_COUNT_BY_TENANT_PRODUCT_SQL)
                .bind(day_start)
                .bind(day_end)
                .bind(tid)
                .bind(pid)
                .fetch_one(billing_db)
                .await
        }
    };
    query_res.map_err(|e| {
        error!("Database error counting rollup usage for reconciliation: {e}");
        BillingError::Database
    })
}

/// Structured scope pushed down identically to OLTP rollup and OLAP `ClickHouse` queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconciliationScope {
    Global,
    Tenant {
        tenant_id: uuid::Uuid,
        tenant_code: Option<String>,
    },
    Product {
        product_id: String,
    },
}

/// Parse `(scope_type, scope_id)` into a validated [`ReconciliationScope`] so reconciliation
/// never silently ignores caller scope filters.
///
/// # Errors
///
/// Returns [`BillingError::Validation`] when `scope_type` is unknown or `scope_id` is invalid.
pub fn parse_reconciliation_scope(
    scope_type: &str,
    scope_id: &str,
) -> Result<ReconciliationScope, BillingError> {
    let kind = scope_type.trim().to_ascii_lowercase();
    let raw_id = scope_id.trim();
    match kind.as_str() {
        "system" => {
            if !raw_id.is_empty() && !raw_id.eq_ignore_ascii_case("system") {
                return Err(BillingError::Validation(format!(
                    "scope_id '{raw_id}' must be empty for system reconciliation scope"
                )));
            }
            Ok(ReconciliationScope::Global)
        }
        "tenant" => {
            if raw_id.is_empty() {
                return Err(BillingError::Validation(
                    "scope_id is required when scope_type = 'tenant'".to_string(),
                ));
            }
            // Support either `<tenant_uuid>` or `<tenant_uuid>:<tenant_code>`
            let (uuid_part, code_part) = match raw_id.split_once(':') {
                Some((u, c)) => (
                    u.trim(),
                    Some(c.trim()).filter(|s| !s.is_empty()).map(str::to_string),
                ),
                None => (raw_id, None),
            };
            if let Some(ref tc) = code_part
                && tc.len() > 128
            {
                return Err(BillingError::Validation(
                    "tenant_code in scope_id exceeds 128 characters".to_string(),
                ));
            }
            let tenant_id = uuid::Uuid::parse_str(uuid_part).map_err(|_| {
                BillingError::Validation(format!(
                    "scope_id '{raw_id}' must be a valid tenant UUID when scope_type = 'tenant'"
                ))
            })?;
            Ok(ReconciliationScope::Tenant {
                tenant_id,
                tenant_code: code_part,
            })
        }
        "product" => {
            if raw_id.is_empty() || raw_id.len() > 100 {
                return Err(BillingError::Validation(
                    "scope_id must be 1..=100 chars when scope_type = 'product'".to_string(),
                ));
            }
            Ok(ReconciliationScope::Product {
                product_id: raw_id.to_string(),
            })
        }
        _ => Err(BillingError::Validation(format!(
            "scope_type '{scope_type}' must be one of: system, tenant, product"
        ))),
    }
}

/// Build the OLAP `billing_funnel_ch` JSON request body (`request_logs FINAL WHERE event_target = 'gateway'`
/// with `countIf(request_logs.billable = 1)` and `[start, end)` Unix-second bounds).
#[must_use]
pub fn build_gateway_billable_olap_query(
    day_start: DateTime<Utc>,
    day_end: DateTime<Utc>,
    scope: &ReconciliationScope,
) -> Option<serde_json::Value> {
    let mut params = serde_json::Map::new();
    params.insert(
        "start".to_string(),
        serde_json::Value::Number(day_start.timestamp().into()),
    );
    params.insert(
        "end".to_string(),
        serde_json::Value::Number(day_end.timestamp().into()),
    );
    match scope {
        ReconciliationScope::Global => {}
        ReconciliationScope::Product { product_id } => {
            params.insert(
                "product_id".to_string(),
                serde_json::Value::String(product_id.clone()),
            );
        }
        ReconciliationScope::Tenant {
            tenant_code: Some(code),
            ..
        } => {
            params.insert(
                "tenant_code".to_string(),
                serde_json::Value::String(code.clone()),
            );
        }
        ReconciliationScope::Tenant {
            tenant_code: None, ..
        } => return None,
    }
    Some(serde_json::json!({
        "template": "billing_funnel_ch",
        "params": params,
    }))
}

/// Send a reconciliation alert webhook via an SSRF-checked HTTP client (10s timeout,
/// disabled redirects, literal-IP + connect-time DNS validation).
///
/// # Errors
///
/// Returns an error description if SSRF validation rejects the URL, transport fails, or status is non-2xx.
pub async fn send_reconciliation_alert_webhook(
    ssrf: &SsrfChecker,
    client: &reqwest::Client,
    webhook_url: &str,
    payload: &serde_json::Value,
) -> Result<(), String> {
    let req = ssrf
        .checked_post(client, webhook_url.trim())
        .map_err(|e| format!("SSRF blocked reconciliation webhook: {e}"))?;
    let resp = req
        .json(payload)
        .send()
        .await
        .map_err(|e| format!("reconciliation webhook transport error: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "reconciliation webhook returned HTTP {}",
            resp.status()
        ));
    }
    Ok(())
}

const UPSTREAM_SETTLEMENT_LOCK_KEY: i64 = 0x6D7A_6272_7573_7431;

struct UpstreamSettlementLockSession {
    conn: sqlx::pool::PoolConnection<sqlx::Postgres>,
    released: bool,
}

impl Drop for UpstreamSettlementLockSession {
    fn drop(&mut self) {
        if !self.released {
            self.conn.close_on_drop();
        }
    }
}

impl UpstreamSettlementLockSession {
    async fn try_acquire(pool: &PgPool) -> Result<Option<Self>, sqlx::Error> {
        let mut conn = pool.acquire().await?;
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(UPSTREAM_SETTLEMENT_LOCK_KEY)
            .fetch_one(&mut *conn)
            .await?;
        if !acquired {
            drop(conn);
            return Ok(None);
        }
        Ok(Some(Self {
            conn,
            released: false,
        }))
    }

    async fn release(mut self) {
        let unlocked: Result<bool, sqlx::Error> =
            sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
                .bind(UPSTREAM_SETTLEMENT_LOCK_KEY)
                .fetch_one(&mut *self.conn)
                .await;
        if matches!(unlocked, Ok(true)) {
            self.released = true;
        }
    }
}

/// 启动后台上游通道小时成本自动结算同步任务：
/// - 启动时立即回填近 90 日整点窗口（覆盖经营分析最长 90 日周期）并同步 `daily_revenue_cost`；
/// - 随后每 5 分钟增量幂等同步近 2 小时上游结算及近 2 日收入成本汇总。
pub fn spawn_upstream_cost_settlement_sync(
    billing_db: Arc<PgPool>,
    platform_db: Arc<PgPool>,
    analytics_client: Arc<AnalyticsHttpClient>,
) {
    tokio::spawn(async move {
        let mut startup_ok = false;
        for attempt in 1..=5_u8 {
            let lock = match UpstreamSettlementLockSession::try_acquire(billing_db.as_ref()).await {
                Ok(Some(lock)) => lock,
                Ok(None) => {
                    info!(
                        "another replica holds upstream cost settlement lock; skipping startup backfill"
                    );
                    startup_ok = true;
                    break;
                }
                Err(e) => {
                    warn!(attempt, error = %e, "failed to acquire upstream cost settlement lock");
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    continue;
                }
            };
            let now = Utc::now();
            let window_start = floor_to_utc_hour(now - chrono::Duration::days(90));
            let window_end = floor_to_utc_hour(now) + chrono::Duration::hours(1);
            let res = sync_upstream_cost_settlements(
                billing_db.as_ref(),
                platform_db.as_ref(),
                analytics_client.as_ref(),
                window_start,
                window_end,
            )
            .await;
            lock.release().await;
            match res {
                Ok(buckets) => {
                    info!(
                        buckets,
                        "initial upstream cost settlement & daily_revenue_cost sync completed"
                    );
                    startup_ok = true;
                    break;
                }
                Err(e) => {
                    warn!(
                        attempt,
                        error = %e,
                        "initial upstream cost settlement sync failed; retrying shortly"
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                }
            }
        }
        if !startup_ok {
            warn!(
                "initial upstream cost settlement sync exhausted retries; continuing periodic sync"
            );
        }

        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(300));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let lock = match UpstreamSettlementLockSession::try_acquire(billing_db.as_ref()).await {
                Ok(Some(lock)) => lock,
                Ok(None) => continue,
                Err(e) => {
                    warn!(error = %e, "failed to acquire periodic upstream cost settlement lock");
                    continue;
                }
            };
            let now = Utc::now();
            let window_start = floor_to_utc_hour(now) - chrono::Duration::hours(2);
            let window_end = floor_to_utc_hour(now) + chrono::Duration::hours(1);
            let res = sync_upstream_cost_settlements(
                billing_db.as_ref(),
                platform_db.as_ref(),
                analytics_client.as_ref(),
                window_start,
                window_end,
            )
            .await;
            lock.release().await;
            match res {
                Ok(buckets) => {
                    info!(buckets, "periodic upstream cost settlement sync completed");
                }
                Err(e) => {
                    warn!(error = %e, "periodic upstream cost settlement sync failed");
                }
            }
        }
    });
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn execute_upstream_billing_job(
    billing_db: &PgPool,
    platform_db: &PgPool,
    analytics_client: &AnalyticsHttpClient,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
    scope: Option<UpstreamBillScope>,
) -> Result<BillGenerationSummary, BillingError> {
    let bill_id = generate_upstream_bill(
        billing_db,
        platform_db,
        analytics_client,
        period_start,
        period_end,
        scope,
    )
    .await?;

    let bill = repo::get_bill(billing_db, bill_id)
        .await
        .map_err(|e| {
            error!("Database error fetching generated bill: {}", e);
            BillingError::Database
        })?
        .ok_or(BillingError::BillNotFound(bill_id))?;

    let items = repo::list_bill_items(billing_db, &bill)
        .await
        .map_err(|err| {
            error!("Database error listing items for generated bill: {}", err);
            BillingError::Database
        })?;

    Ok(BillGenerationSummary {
        bill_id,
        total_channels: items.len(),
        total_calls: bill.total_calls,
        total_amount: bill.total,
    })
}

#[derive(Debug, Clone, Copy)]
pub struct ReconciliationAuditOptions {
    pub loss_ratio_threshold: Decimal,
    pub include_amount_recon: bool,
}

fn extract_tenant_code_from_request_logs_sample(sample: &serde_json::Value) -> Option<String> {
    sample
        .get("data")
        .and_then(serde_json::Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("tenant_code"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 网关侧 `request_logs` 在左闭右开 `[day_start, day_end)` 内的可计费请求数（`billable = 1`）。
async fn fetch_gateway_billable_count(
    analytics_client: &AnalyticsHttpClient,
    day_start: chrono::DateTime<chrono::Utc>,
    day_end: chrono::DateTime<chrono::Utc>,
    scope: &ReconciliationScope,
) -> Result<i64, String> {
    if let Some(olap_body) = build_gateway_billable_olap_query(day_start, day_end, scope) {
        let resp = analytics_client
            .olap_query(&olap_body)
            .await
            .map_err(|e| format!("gateway billing_funnel_ch olap query failed: {e}"))?;
        let count = resp
            .get("rows")
            .and_then(serde_json::Value::as_array)
            .and_then(|rows| rows.first())
            .and_then(|row| row.get("billable"))
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(u64::saturating_from)))
            .map(i64::saturating_from)
            .ok_or_else(|| "billing_funnel_ch response missing rows[0].billable".to_string())?;
        return Ok(count);
    }

    // Bare tenant UUID fallback: resolve tenant_code from gateway request_logs in the window,
    // then run exact `billing_funnel_ch` (`billable = 1`) for that tenant_code.
    if let ReconciliationScope::Tenant {
        tenant_id,
        tenant_code: None,
    } = scope
    {
        let last_inclusive = day_end - chrono::Duration::nanoseconds(1);
        let sample = analytics_client
            .query_request_logs(&[
                ("start_time", day_start.to_rfc3339()),
                ("end_time", last_inclusive.to_rfc3339()),
                ("event_target", "gateway".to_string()),
                ("tenant_id", tenant_id.to_string()),
                ("page", "1".to_string()),
                ("page_size", "1".to_string()),
            ])
            .await
            .map_err(|e| format!("gateway tenant lookup failed: {e}"))?;
        let resolved_code = extract_tenant_code_from_request_logs_sample(&sample);
        let Some(code) = resolved_code else {
            // Zero gateway logs for this tenant_id in the window -> 0 billable calls.
            return Ok(0);
        };
        let with_code = ReconciliationScope::Tenant {
            tenant_id: *tenant_id,
            tenant_code: Some(code),
        };
        if let Some(olap_body) = build_gateway_billable_olap_query(day_start, day_end, &with_code) {
            let resp = analytics_client
                .olap_query(&olap_body)
                .await
                .map_err(|e| format!("gateway billing_funnel_ch olap query failed: {e}"))?;
            let count = resp
                .get("rows")
                .and_then(serde_json::Value::as_array)
                .and_then(|rows| rows.first())
                .and_then(|row| row.get("billable"))
                .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(u64::saturating_from)))
                .map(i64::saturating_from)
                .ok_or_else(|| "billing_funnel_ch response missing rows[0].billable".to_string())?;
            return Ok(count);
        }
    }

    Ok(0)
}

/// Ratio: billable rollup call count vs gateway billable access count. Use max(sides, 1) as
/// denominator so a near-empty side does not explode the ratio.
fn compute_loss_ratio(billable_call_count: i64, gateway_call_count: i64) -> Decimal {
    let billable = Decimal::from(billable_call_count);
    let gateway = Decimal::from(gateway_call_count);
    let diff = (billable - gateway).abs();
    let denominator = if billable_call_count == 0 && gateway_call_count == 0 {
        Decimal::ONE
    } else {
        Decimal::from(billable_call_count.max(gateway_call_count).max(1))
    };
    diff / denominator
}

/// 对账判定：analytics 任一来源失败 → `error`；否则按阈值 `ok` / `flagged`。
fn classify_reconciliation(
    billable_call_count: i64,
    gateway: &Result<i64, String>,
    upstream_preagg: &Result<i64, String>,
    threshold: Decimal,
) -> (&'static str, Decimal, Option<String>) {
    let errors: Vec<&str> = [gateway, upstream_preagg]
        .into_iter()
        .filter_map(|r| r.as_ref().err().map(String::as_str))
        .collect();
    if !errors.is_empty() {
        return ("error", Decimal::ZERO, Some(errors.join("; ")));
    }
    let gateway_call_count = gateway.as_ref().map_or(0, |v| *v);
    let ratio = compute_loss_ratio(billable_call_count, gateway_call_count);
    let status = if ratio > threshold { "flagged" } else { "ok" };
    (status, ratio, None)
}

async fn amount_recon_details(
    billing_db: &PgPool,
    analytics_client: &AnalyticsHttpClient,
    day_start: chrono::DateTime<chrono::Utc>,
    day_end: chrono::DateTime<chrono::Utc>,
    scope: &ReconciliationScope,
) -> Result<serde_json::Value, BillingError> {
    let mut tx = billing_db.begin().await.map_err(|e| {
        error!("Database error starting amount_recon snapshot tx: {}", e);
        BillingError::Database
    })?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            error!(
                "Database error setting REPEATABLE READ on amount_recon tx: {}",
                e
            );
            BillingError::Database
        })?;
    let out = match scope {
        ReconciliationScope::Global | ReconciliationScope::Tenant { .. } => {
            let tenant_filter = match scope {
                ReconciliationScope::Tenant { tenant_id, .. } => Some(*tenant_id),
                _ => None,
            };
            account_amount_recon_details(&mut tx, day_start, day_end, tenant_filter).await?
        }
        ReconciliationScope::Product { product_id } => {
            product_amount_recon_details(&mut tx, analytics_client, day_start, day_end, product_id)
                .await?
        }
    };
    let _ = tx.commit().await;
    Ok(out)
}

async fn account_amount_recon_details(
    conn: &mut sqlx::PgConnection,
    day_start: chrono::DateTime<chrono::Utc>,
    day_end: chrono::DateTime<chrono::Utc>,
    tenant_filter: Option<uuid::Uuid>,
) -> Result<serde_json::Value, BillingError> {
    let usage_amount =
        repo::sum_usage_billable_amount_on_conn(conn, day_start, day_end, tenant_filter, None)
            .await
            .map_err(|e| map_rollup_query_err(e, "Database error summing usage billable_amount"))?;
    let ledger_charge_amount =
        repo::sum_ledger_charge_amount_on_conn(conn, day_start, day_end, tenant_filter)
            .await
            .map_err(|e| {
                error!("Database error summing ledger CHARGE entries: {}", e);
                BillingError::Database
            })?;
    let transactions_charge_amount =
        repo::sum_transactions_charge_amount_on_conn(conn, day_start, day_end, tenant_filter)
            .await
            .map_err(|e| {
                error!("Database error summing charge transactions: {}", e);
                BillingError::Database
            })?;
    let amount_diff = (usage_amount - ledger_charge_amount)
        .abs()
        .max((ledger_charge_amount - transactions_charge_amount).abs());
    let exact_period_bill_items = repo::sum_bill_items_total_for_exact_period_on_conn(
        conn,
        day_start,
        day_end,
        tenant_filter,
        None,
    )
    .await
    .map_err(|e| {
        error!("Database error summing exact-period bill_items: {}", e);
        BillingError::Database
    })?;
    let mut obj = serde_json::json!({
        "usage_billable_amount": usage_amount.to_string(),
        "ledger_charge_amount": ledger_charge_amount.to_string(),
        "transactions_charge_amount": transactions_charge_amount.to_string(),
        "amount_diff": amount_diff.to_string(),
        "bill_items_total": exact_period_bill_items.unwrap_or(ledger_charge_amount).to_string(),
    });
    if let Some(bill_total) = exact_period_bill_items
        && let Some(map) = obj.as_object_mut()
    {
        map.insert(
            "bill_items_exact_period_diff".to_string(),
            serde_json::Value::String((usage_amount - bill_total).abs().to_string()),
        );
    }
    Ok(obj)
}

async fn product_amount_recon_details(
    conn: &mut sqlx::PgConnection,
    analytics_client: &AnalyticsHttpClient,
    day_start: chrono::DateTime<chrono::Utc>,
    day_end: chrono::DateTime<chrono::Utc>,
    pid: &str,
) -> Result<serde_json::Value, BillingError> {
    let rollup_amount =
        repo::sum_usage_billable_amount_on_conn(conn, day_start, day_end, None, Some(pid))
            .await
            .map_err(|e| {
                map_rollup_query_err(e, "Database error summing product rollup billable_amount")
            })?;
    let ch_summary = analytics_client
        .billing_charges_product_summary(day_start.timestamp(), day_end.timestamp())
        .await
        .map_err(|err| match err {
            crate::analytics_client::AnalyticsError::Upstream {
                status: StatusCode::BAD_REQUEST,
                body,
            } => {
                let msg = body
                    .get("message")
                    .or_else(|| body.get("error"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("billing_charges 查询参数无效或超出保留期");
                BillingError::Validation(msg.to_string())
            }
            other => BillingError::Analytics(other),
        })?;
    let raw_usage_amount = ch_summary
        .rows
        .iter()
        .find(|row| row.product_id == pid)
        .map(|row| {
            Decimal::from_str(row.billable_amount.trim()).map_err(|e| {
                error!(
                    product_id = pid,
                    raw = %row.billable_amount,
                    error = %e,
                    "Invalid decimal amount returned by billing-charges/product-summary"
                );
                BillingError::Database
            })
        })
        .transpose()?
        .unwrap_or(Decimal::ZERO);
    let exact_period_bill_items = repo::sum_bill_items_total_for_exact_period_on_conn(
        conn,
        day_start,
        day_end,
        None,
        Some(pid),
    )
    .await
    .map_err(|e| {
        error!(
            "Database error summing exact-period product bill_items: {}",
            e
        );
        BillingError::Database
    })?;
    let bill_diff = exact_period_bill_items.map_or(Decimal::ZERO, |bill_total| {
        (raw_usage_amount - bill_total).abs()
    });
    let amount_diff = (raw_usage_amount - rollup_amount).abs().max(bill_diff);
    let mut obj = serde_json::json!({
        "usage_billable_amount": raw_usage_amount.to_string(),
        "usage_rollup_amount": rollup_amount.to_string(),
        "amount_diff": amount_diff.to_string(),
        "bill_items_total": exact_period_bill_items.unwrap_or(rollup_amount).to_string(),
    });
    if let Some(bill_total) = exact_period_bill_items
        && let Some(map) = obj.as_object_mut()
    {
        map.insert(
            "bill_items_exact_period_diff".to_string(),
            serde_json::Value::String((raw_usage_amount - bill_total).abs().to_string()),
        );
    }
    Ok(obj)
}

fn shanghai_offset() -> chrono::FixedOffset {
    chrono::FixedOffset::east_opt(8 * 3600).expect("+08:00 offset")
}

/// Half-open Asia/Shanghai (`UTC+8`) day bounds `[00:00:00+08:00, next_day 00:00:00+08:00)`.
///
/// # Errors
///
/// Returns `BillingError::Validation` if `reconciliation_date` overflows `NaiveDate::succ_opt`
/// or cannot construct midnight timestamps.
pub fn reconciliation_day_bounds(
    reconciliation_date: chrono::NaiveDate,
) -> Result<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>), BillingError> {
    use chrono::TimeZone;
    let tz = shanghai_offset();
    let start_naive = reconciliation_date.and_hms_opt(0, 0, 0).ok_or_else(|| {
        BillingError::Validation(format!(
            "invalid reconciliation day start for date {reconciliation_date}"
        ))
    })?;
    let day_start = tz
        .from_local_datetime(&start_naive)
        .single()
        .ok_or_else(|| {
            BillingError::Validation(format!(
                "ambiguous reconciliation day start for date {reconciliation_date}"
            ))
        })?
        .with_timezone(&Utc);
    let next_date = reconciliation_date.succ_opt().ok_or_else(|| {
        BillingError::Validation(format!(
            "invalid reconciliation next day for date {reconciliation_date}"
        ))
    })?;
    let end_naive = next_date.and_hms_opt(0, 0, 0).ok_or_else(|| {
        BillingError::Validation(format!(
            "invalid reconciliation day end for date {reconciliation_date}"
        ))
    })?;
    let day_end = tz
        .from_local_datetime(&end_naive)
        .single()
        .ok_or_else(|| {
            BillingError::Validation(format!(
                "ambiguous reconciliation day end for date {reconciliation_date}"
            ))
        })?
        .with_timezone(&Utc);

    Ok((day_start, day_end))
}

/// Upstream (supplier-side) call count over `[day_start, day_end)` (reference value).
async fn fetch_preagg_call_count(
    analytics_client: &AnalyticsHttpClient,
    day_start: chrono::DateTime<chrono::Utc>,
    day_end: chrono::DateTime<chrono::Utc>,
    scope: &ReconciliationScope,
) -> Result<i64, String> {
    match scope {
        ReconciliationScope::Global => {
            let hourly_val = analytics_client
                .fetch_upstream_hourly_usage(
                    &day_start.to_rfc3339(),
                    &day_end.to_rfc3339(),
                    None,
                    None,
                )
                .await
                .map_err(|e| format!("upstream hourly summary failed: {e}"))?;
            Ok(hourly_val.as_array().map_or(0, |arr| {
                arr.iter()
                    .filter_map(|row| row.get("total_calls").and_then(serde_json::Value::as_i64))
                    .sum()
            }))
        }
        ReconciliationScope::Tenant { .. } | ReconciliationScope::Product { .. } => {
            // Bypass upstream logs can be filtered by tenant_id / product_id via request histogram
            // over the exact half-open [day_start, day_end) window.
            let mut params = vec![
                ("start_time", day_start.to_rfc3339()),
                ("end_time", day_end.to_rfc3339()),
                ("event_target", "bypass".to_string()),
            ];
            match scope {
                ReconciliationScope::Tenant { tenant_id, .. } => {
                    params.push(("tenant_id", tenant_id.to_string()));
                }
                ReconciliationScope::Product { product_id } => {
                    params.push(("product_id", product_id.clone()));
                }
                ReconciliationScope::Global => {}
            }
            let hist = analytics_client
                .request_histogram(&params)
                .await
                .map_err(|e| format!("scoped upstream histogram failed: {e}"))?;
            Ok(hist
                .get("total")
                .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(u64::saturating_from)))
                .map_or(0, i64::saturating_from))
        }
    }
}

fn map_rollup_query_err(err: repo::RollupQueryError, context: &'static str) -> BillingError {
    match err {
        repo::RollupQueryError::InvalidWindow(msg) => BillingError::Validation(msg),
        repo::RollupQueryError::Database(db_err) => {
            error!("{context}: {db_err}");
            BillingError::Database
        }
    }
}

fn build_reconciliation_details(
    billable_call_count: i64,
    gateway_call_count: i64,
    upstream_preagg_call_count: i64,
    reconciliation_date: chrono::NaiveDate,
    (day_start, day_end): (DateTime<Utc>, DateTime<Utc>),
    loss_ratio_threshold: Decimal,
    error_reason: Option<&str>,
) -> serde_json::Value {
    let mut details = serde_json::json!({
        "billable_calls": billable_call_count,
        "gateway_calls": gateway_call_count,
        "upstream_preagg_calls": upstream_preagg_call_count,
        "audit_date": reconciliation_date.to_string(),
        "window_start": day_start.to_rfc3339(),
        "window_end": day_end.to_rfc3339(),
        "loss_ratio_threshold": loss_ratio_threshold.to_string(),
        "notes": "billable=usage_hourly_rollup ∪ usage_rollup_delta(billable_call_count>0); gateway=gateway request_logs FINAL (billable=1); upstream_preagg=bypass request_logs (reference)",
    });
    if let (Some(reason), Some(obj)) = (error_reason, details.as_object_mut()) {
        obj.insert(
            "error".to_string(),
            serde_json::Value::String(reason.to_string()),
        );
    }
    details
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn execute_reconciliation_audit(
    billing_db: &PgPool,
    analytics_client: &AnalyticsHttpClient,
    reconciliation_date: chrono::NaiveDate,
    scope_type: &str,
    scope_id: &str,
    options: ReconciliationAuditOptions,
) -> Result<ReconciliationAuditResult, BillingError> {
    let scope = parse_reconciliation_scope(scope_type, scope_id)?;
    let loss_ratio_threshold = options.loss_ratio_threshold;
    let (day_start, day_end) = reconciliation_day_bounds(reconciliation_date)?;

    let (tenant_filter, product_filter) = match &scope {
        ReconciliationScope::Global => (None, None),
        ReconciliationScope::Tenant { tenant_id, .. } => (Some(*tenant_id), None),
        ReconciliationScope::Product { product_id } => (None, Some(product_id.as_str())),
    };

    let billable_call_count: i64 = count_reconciliation_usage(
        billing_db,
        day_start,
        day_end,
        tenant_filter,
        product_filter,
    )
    .await?;

    let gateway = fetch_gateway_billable_count(analytics_client, day_start, day_end, &scope).await;
    let upstream_preagg =
        fetch_preagg_call_count(analytics_client, day_start, day_end, &scope).await;
    let (status, loss_ratio, error_reason) = classify_reconciliation(
        billable_call_count,
        &gateway,
        &upstream_preagg,
        loss_ratio_threshold,
    );
    if let Some(reason) = &error_reason {
        error!("reconciliation audit {reconciliation_date} analytics error: {reason}");
    }
    let gateway_call_count = gateway.unwrap_or(0);
    let upstream_preagg_call_count = upstream_preagg.unwrap_or(0);

    let mut details = build_reconciliation_details(
        billable_call_count,
        gateway_call_count,
        upstream_preagg_call_count,
        reconciliation_date,
        (day_start, day_end),
        loss_ratio_threshold,
        error_reason.as_deref(),
    );

    if options.include_amount_recon {
        let amount_recon =
            amount_recon_details(billing_db, analytics_client, day_start, day_end, &scope).await?;
        if let Some(obj) = details.as_object_mut() {
            obj.insert("amount_recon".to_string(), amount_recon);
        }
    }

    let discrepancy_id = repo::insert_reconciliation_discrepancy(
        billing_db,
        repo::InsertReconciliationDiscrepancyParams {
            reconciliation_date,
            scope_type,
            scope_id,
            billable_call_count,
            upstream_preagg_call_count,
            gateway_call_count,
            discrepancy_ratio: loss_ratio,
            status,
            details: Some(details),
        },
    )
    .await
    .map_err(|e| {
        error!("Database error inserting reconciliation discrepancy: {}", e);
        BillingError::Database
    })?;

    Ok(ReconciliationAuditResult {
        discrepancy_id,
        reconciliation_date,
        scope_type: scope_type.to_string(),
        scope_id: scope_id.to_string(),
        billable_call_count,
        upstream_preagg_call_count,
        gateway_call_count,
        error: error_reason,
        loss_ratio,
        loss_ratio_threshold,
        status: status.to_string(),
    })
}

const ALLOWED_DISCREPANCY_STATUSES: &[&str] =
    &["ok", "flagged", "error", "acknowledged", "resolved"];

fn is_allowed_status_transition(from: &str, to: &str) -> bool {
    if from == to {
        return true;
    }
    matches!(
        (from, to),
        ("ok" | "flagged" | "error", "acknowledged" | "resolved") | ("acknowledged", "resolved")
    )
}

/// `list_reconciliation_discrepancies` 的入参。
pub struct ListDiscrepanciesParams {
    pub from: Option<chrono::NaiveDate>,
    pub to: Option<chrono::NaiveDate>,
    pub status: Option<String>,
    pub scope_type: Option<String>,
    pub scope_id: Option<String>,
    pub search: Option<String>,
    pub filters_json: Option<String>,
    pub page: u32,
    pub page_size: u32,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_reconciliation_discrepancies(
    billing_db: &PgPool,
    params: ListDiscrepanciesParams,
) -> Result<ReconciliationDiscrepancyListResponse, BillingError> {
    let ListDiscrepanciesParams {
        from,
        to,
        status,
        scope_type,
        scope_id,
        search,
        filters_json,
        page,
        page_size,
    } = params;
    validate_limit(page_size)?;
    let page = page.max(1);
    let status = status
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());
    if let Some(ref s) = status
        && !ALLOWED_DISCREPANCY_STATUSES.contains(&s.as_str())
    {
        return Err(BillingError::Validation(format!(
            "status must be one of: {}",
            ALLOWED_DISCREPANCY_STATUSES.join(", ")
        )));
    }
    let scope_type = scope_type
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let scope_id = scope_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let search = search
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let filters = crate::list_query::parse_and_validate_filters(
        filters_json.as_deref(),
        &crate::list_query::reconciliation_catalog(),
    )
    .map_err(|e| BillingError::Validation(e.message))?;
    let offset = mazbri_core::validation::limits::pagination_offset_i64(page, page_size);
    let list_params = repo::ListReconciliationDiscrepanciesParams {
        from,
        to,
        status: status.as_deref(),
        scope_type: scope_type.as_deref(),
        scope_id: scope_id.as_deref(),
        search: search.as_deref(),
        filters: &filters,
        limit: i64::from(page_size),
        offset,
    };
    let total = repo::count_reconciliation_discrepancies(billing_db, &list_params)
        .await
        .map_err(|e| {
            error!(
                "Database error counting reconciliation discrepancies: {}",
                e
            );
            BillingError::Database
        })?;
    let items = repo::list_reconciliation_discrepancies(billing_db, list_params)
        .await
        .map_err(|e| {
            error!("Database error listing reconciliation discrepancies: {}", e);
            BillingError::Database
        })?;
    let total_pages = if total == 0 {
        0
    } else {
        mazbri_core::num::f64_to_u64(
            (mazbri_core::num::i64_to_f64(total) / f64::from(page_size)).ceil(),
        )
    };
    Ok(ReconciliationDiscrepancyListResponse {
        items,
        total,
        page,
        page_size,
        total_pages,
    })
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_reconciliation_discrepancy(
    billing_db: &PgPool,
    id: uuid::Uuid,
    new_status: &str,
    resolution_note: Option<&str>,
    resolved_by: Option<uuid::Uuid>,
) -> Result<repo::ReconciliationDiscrepancyRow, BillingError> {
    let new_status = new_status.trim().to_lowercase();
    if !ALLOWED_DISCREPANCY_STATUSES.contains(&new_status.as_str()) {
        return Err(BillingError::Validation(format!(
            "status must be one of: {}",
            ALLOWED_DISCREPANCY_STATUSES.join(", ")
        )));
    }
    if new_status != "acknowledged" && new_status != "resolved" {
        return Err(BillingError::Validation(
            "PATCH only allows status=acknowledged or status=resolved".to_string(),
        ));
    }

    let existing = repo::get_reconciliation_discrepancy(billing_db, id)
        .await
        .map_err(|e| {
            error!(
                "Database error fetching reconciliation discrepancy {}: {}",
                id, e
            );
            BillingError::Database
        })?
        .ok_or(BillingError::DiscrepancyNotFound(id))?;

    if existing.status == "resolved" && new_status != "resolved" {
        return Err(BillingError::Validation(
            "resolved discrepancies cannot transition to another status".to_string(),
        ));
    }
    if !is_allowed_status_transition(&existing.status, &new_status) {
        return Err(BillingError::Validation(format!(
            "invalid status transition from '{}' to '{}'",
            existing.status, new_status
        )));
    }

    let note = resolution_note.map(str::trim).filter(|s| !s.is_empty());

    repo::update_reconciliation_discrepancy(
        billing_db,
        repo::UpdateReconciliationDiscrepancyParams {
            id,
            status: &new_status,
            resolution_note: note,
            resolved_by,
        },
    )
    .await
    .map_err(|e| {
        error!(
            "Database error updating reconciliation discrepancy {}: {}",
            id, e
        );
        BillingError::Database
    })?
    .ok_or(BillingError::DiscrepancyNotFound(id))
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn delete_reconciliation_discrepancy(
    billing_db: &PgPool,
    id: uuid::Uuid,
) -> Result<uuid::Uuid, BillingError> {
    let deleted = repo::delete_reconciliation_discrepancy(billing_db, id)
        .await
        .map_err(|e| {
            error!(
                "Database error deleting reconciliation discrepancy {}: {}",
                id, e
            );
            BillingError::Database
        })?;
    deleted.ok_or(BillingError::DiscrepancyNotFound(id))
}

const ALLOWED_BILL_ADJUSTMENT_TYPES: &[&str] = &["credit", "debit", "correction", "other"];

/// Option A: ledger-only bill adjustment (does NOT change `tenant_accounts.balance`).
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn create_bill_adjustment(
    billing_db: &PgPool,
    bill_id: uuid::Uuid,
    adjustment_type: &str,
    amount: Decimal,
    reason: &str,
    operator_id: Option<uuid::Uuid>,
) -> Result<repo::BillingAdjustmentRow, BillingError> {
    let adjustment_type = adjustment_type.trim().to_lowercase();
    if !ALLOWED_BILL_ADJUSTMENT_TYPES.contains(&adjustment_type.as_str()) {
        return Err(BillingError::Validation(format!(
            "adjustment_type must be one of: {}",
            ALLOWED_BILL_ADJUSTMENT_TYPES.join(", ")
        )));
    }
    if amount <= Decimal::ZERO {
        return Err(BillingError::Validation(
            "amount must be greater than zero".to_string(),
        ));
    }
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(BillingError::Validation("reason is required".to_string()));
    }

    let bill = repo::get_bill(billing_db, bill_id)
        .await
        .map_err(|e| {
            error!("Database error fetching bill {}: {}", bill_id, e);
            BillingError::Database
        })?
        .ok_or(BillingError::BillNotFound(bill_id))?;

    let id = repo::insert_billing_adjustment(
        billing_db,
        repo::InsertBillingAdjustmentParams {
            bill_id: Some(bill_id),
            tenant_id: bill.tenant_id,
            adjustment_type: &adjustment_type,
            amount,
            reason,
            reference_period_start: bill.period_start,
            reference_period_end: bill.period_end,
            status: "posted",
            operator_id,
        },
    )
    .await
    .map_err(|e| {
        error!("Database error inserting billing adjustment: {}", e);
        BillingError::Database
    })?;

    repo::get_billing_adjustment(billing_db, id)
        .await
        .map_err(|e| {
            error!("Database error loading billing adjustment {}: {}", id, e);
            BillingError::Database
        })?
        .ok_or(BillingError::AdjustmentNotFound(id))
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_bill_adjustments_for_bill(
    billing_db: &PgPool,
    bill_id: uuid::Uuid,
) -> Result<Vec<repo::BillingAdjustmentRow>, BillingError> {
    let _ = repo::get_bill(billing_db, bill_id)
        .await
        .map_err(|e| {
            error!("Database error fetching bill {}: {}", bill_id, e);
            BillingError::Database
        })?
        .ok_or(BillingError::BillNotFound(bill_id))?;

    repo::list_billing_adjustments_for_bill(billing_db, bill_id)
        .await
        .map_err(|e| {
            error!(
                "Database error listing adjustments for bill {}: {}",
                bill_id, e
            );
            BillingError::Database
        })
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_billing_adjustments(
    billing_db: &PgPool,
    bill_id: Option<uuid::Uuid>,
    tenant_id: Option<uuid::Uuid>,
    status: Option<String>,
    page: u32,
    page_size: u32,
) -> Result<BillingAdjustmentListResponse, BillingError> {
    validate_limit(page_size)?;
    let page = page.max(1);
    let status = status
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());
    if let Some(ref s) = status
        && s != "posted"
        && s != "void"
    {
        return Err(BillingError::Validation(
            "status must be posted or void".to_string(),
        ));
    }
    let offset = mazbri_core::validation::limits::pagination_offset_i64(page, page_size);
    let params = repo::ListBillingAdjustmentsParams {
        bill_id,
        tenant_id,
        status: status.as_deref(),
        limit: i64::from(page_size),
        offset,
    };
    let total = repo::count_billing_adjustments(billing_db, &params)
        .await
        .map_err(|e| {
            error!("Database error counting billing adjustments: {}", e);
            BillingError::Database
        })?;
    let items = repo::list_billing_adjustments(billing_db, params)
        .await
        .map_err(|e| {
            error!("Database error listing billing adjustments: {}", e);
            BillingError::Database
        })?;
    let total_pages = if total == 0 {
        0
    } else {
        mazbri_core::num::f64_to_u64(
            (mazbri_core::num::i64_to_f64(total) / f64::from(page_size)).ceil(),
        )
    };
    Ok(BillingAdjustmentListResponse {
        items,
        total,
        page,
        page_size,
        total_pages,
    })
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn void_bill_adjustment(
    billing_db: &PgPool,
    adjustment_id: uuid::Uuid,
) -> Result<repo::BillingAdjustmentRow, BillingError> {
    let existing = repo::get_billing_adjustment(billing_db, adjustment_id)
        .await
        .map_err(|e| {
            error!(
                "Database error fetching billing adjustment {}: {}",
                adjustment_id, e
            );
            BillingError::Database
        })?
        .ok_or(BillingError::AdjustmentNotFound(adjustment_id))?;

    if existing.status == "void" {
        return Ok(existing);
    }

    repo::void_billing_adjustment(billing_db, adjustment_id)
        .await
        .map_err(|e| {
            error!(
                "Database error voiding billing adjustment {}: {}",
                adjustment_id, e
            );
            BillingError::Database
        })?
        .ok_or(BillingError::AdjustmentNotFound(adjustment_id))
}

/// Inclusive Asia/Shanghai (`UTC+8`) calendar-date span of a half-open `[period_start, period_end)` billing period.
#[must_use]
pub fn inclusive_date_span_for_half_open_period(
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
) -> (chrono::NaiveDate, chrono::NaiveDate) {
    let tz = shanghai_offset();
    let from = period_start.with_timezone(&tz).date_naive();
    let effective_end = if period_end > period_start {
        period_end - chrono::Duration::nanoseconds(1)
    } else {
        period_end
    };
    (from, effective_end.with_timezone(&tz).date_naive())
}

#[derive(Debug, Clone, Copy)]
pub struct OpenDiscrepancySummary {
    pub count: i64,
    pub from: chrono::NaiveDate,
    pub to: chrono::NaiveDate,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn open_discrepancy_summary_for_period(
    billing_db: &PgPool,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
) -> Result<Option<OpenDiscrepancySummary>, BillingError> {
    let (from, to) = inclusive_date_span_for_half_open_period(period_start, period_end);
    let count = repo::count_open_discrepancies_in_range(billing_db, from, to)
        .await
        .map_err(|e| {
            error!("Database error counting open discrepancies: {}", e);
            BillingError::Database
        })?;
    if count > 0 {
        Ok(Some(OpenDiscrepancySummary { count, from, to }))
    } else {
        Ok(None)
    }
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn open_discrepancy_warning_for_period(
    billing_db: &PgPool,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
) -> Result<Option<String>, BillingError> {
    Ok(
        open_discrepancy_summary_for_period(billing_db, period_start, period_end)
            .await?
            .map(|summary| {
                format!(
                    "{} open usage-reconciliation discrepancies (flagged/acknowledged) overlap period {}..{}",
                    summary.count, summary.from, summary.to
                )
            }),
    )
}

/// 定时对账（后台 supervisor）的系统审计事件：`actor_type = system`，无操作人。
///
/// `outcome` 为对账结果或错误描述；`alert_sent` 表示 flagged 告警 webhook 是否发送成功。
#[must_use]
pub fn scheduled_reconciliation_audit(
    outcome: Result<&ReconciliationAuditResult, &str>,
    alert_sent: Option<bool>,
) -> crate::audit::AuditLogRequest {
    use crate::audit::{ActorType, AuditAction, AuditLogRequest, AuditResourceType, AuditStatus};
    let base = AuditLogRequest {
        actor_type: ActorType::System,
        action: AuditAction::ReconciliationRun,
        resource_type: AuditResourceType::Billing,
        ..AuditLogRequest::default()
    };
    match outcome {
        Ok(result) => AuditLogRequest {
            resource_id: Some(result.discrepancy_id.to_string()),
            details: Some(serde_json::json!({
                "trigger": "schedule",
                "reconciliation_date": result.reconciliation_date.to_string(),
                "scope_type": result.scope_type,
                "scope_id": result.scope_id,
                "result_status": result.status,
                "billable_call_count": result.billable_call_count,
                "upstream_preagg_call_count": result.upstream_preagg_call_count,
                "gateway_call_count": result.gateway_call_count,
                "loss_ratio": result.loss_ratio.to_string(),
                "loss_ratio_threshold": result.loss_ratio_threshold.to_string(),
                "alert_sent": alert_sent,
            })),
            ..base
        },
        Err(error) => AuditLogRequest {
            details: Some(serde_json::json!({ "trigger": "schedule" })),
            status: AuditStatus::Failure,
            error_message: Some(error.chars().take(500).collect()),
            failure_reason: Some("server_error".to_string()),
            ..base
        },
    }
}

#[cfg(test)]
mod recon_classify_tests {
    use super::{
        BillingError, PgPool, RECON_ROLLUP_COUNT_ALL_SQL, ReconciliationScope,
        build_gateway_billable_olap_query, classify_reconciliation, count_reconciliation_usage,
        extract_tenant_code_from_request_logs_sample, inclusive_date_span_for_half_open_period,
        parse_reconciliation_scope, reconciliation_day_bounds, send_reconciliation_alert_webhook,
    };
    use chrono::{DateTime, NaiveDate, Utc};
    use mazbri_core::net::ssrf::SsrfChecker;
    use rust_decimal::Decimal;
    use std::time::Duration;

    fn threshold() -> Decimal {
        Decimal::new(5, 2)
    }

    #[test]
    fn normal_is_ok() {
        let (status, _, err) = classify_reconciliation(100, &Ok(100), &Ok(100), threshold());
        assert_eq!(status, "ok");
        assert!(err.is_none());
    }

    #[test]
    fn analytics_failure_is_error() {
        let (status, ratio, err) =
            classify_reconciliation(100, &Err("down".into()), &Ok(100), threshold());
        assert_eq!(status, "error");
        assert_eq!(ratio, Decimal::ZERO);
        assert_eq!(err.as_deref(), Some("down"));
        let (status, _, _) =
            classify_reconciliation(100, &Ok(100), &Err("preagg down".into()), threshold());
        assert_eq!(status, "error");
    }

    #[test]
    fn over_threshold_is_flagged() {
        let (status, _, _) = classify_reconciliation(100, &Ok(80), &Ok(80), threshold());
        assert_eq!(status, "flagged");
    }

    #[test]
    fn reconciliation_day_bounds_use_next_day_midnight_exclusive() {
        let d = NaiveDate::from_ymd_opt(2026, 11, 10).expect("date");
        let (start, end) = reconciliation_day_bounds(d).expect("bounds");
        assert_eq!(start.to_rfc3339(), "2026-11-09T16:00:00+00:00");
        assert_eq!(end.to_rfc3339(), "2026-11-10T16:00:00+00:00");

        // Sub-second event at 23:59:59.999999+08:00 must fall strictly inside [start, end)
        let last_micro = DateTime::parse_from_rfc3339("2026-11-10T23:59:59.999999+08:00")
            .expect("dt")
            .with_timezone(&Utc);
        assert!(last_micro >= start && last_micro < end);
        assert!(!(end >= start && end < end));

        // Half-open period [2026-11-10T00:00:00+08:00, 2026-11-11T00:00:00+08:00) maps to single date 2026-11-10
        let (from_d, to_d) = inclusive_date_span_for_half_open_period(start, end);
        assert_eq!(from_d, d);
        assert_eq!(to_d, d);

        assert!(RECON_ROLLUP_COUNT_ALL_SQL.contains("FROM usage_hourly_rollup"));
        assert!(RECON_ROLLUP_COUNT_ALL_SQL.contains("FROM usage_rollup_delta"));
        assert!(RECON_ROLLUP_COUNT_ALL_SQL.contains("bucket_hour >= $1 AND bucket_hour < $2"));
        assert!(RECON_ROLLUP_COUNT_ALL_SQL.contains("billable_call_count > 0"));
    }

    #[tokio::test]
    async fn count_reconciliation_usage_rejects_non_hour_aligned_window() {
        let pool = PgPool::connect_lazy("postgres://127.0.0.1:1/unused").expect("lazy pool");
        let start = DateTime::parse_from_rfc3339("2026-11-10T00:00:01Z")
            .expect("start")
            .with_timezone(&Utc);
        let end = DateTime::parse_from_rfc3339("2026-11-11T00:00:00Z")
            .expect("end")
            .with_timezone(&Utc);
        let err = count_reconciliation_usage(&pool, start, end, None, None)
            .await
            .expect_err("non-aligned must fail");
        assert!(matches!(err, BillingError::Validation(_)));
    }

    #[test]
    fn scope_parsing_and_olap_query_pushdown() {
        assert_eq!(
            parse_reconciliation_scope("system", "").expect("system"),
            ReconciliationScope::Global
        );
        assert!(parse_reconciliation_scope("system", "unexpected").is_err());
        assert!(parse_reconciliation_scope("system", "*").is_err());
        assert!(parse_reconciliation_scope("global", "").is_err());
        assert!(parse_reconciliation_scope("all", "").is_err());
        assert!(parse_reconciliation_scope("unknown", "x").is_err());

        let prod = parse_reconciliation_scope("product", "8000000001").expect("product");
        assert_eq!(
            prod,
            ReconciliationScope::Product {
                product_id: "8000000001".to_string()
            }
        );

        let d = NaiveDate::from_ymd_opt(2026, 11, 10).expect("date");
        let (start, end) = reconciliation_day_bounds(d).expect("bounds");
        let olap = build_gateway_billable_olap_query(start, end, &prod).expect("olap body");
        assert_eq!(olap["template"], "billing_funnel_ch");
        assert_eq!(olap["params"]["product_id"], "8000000001");
        assert_eq!(olap["params"]["start"], start.timestamp());
        assert_eq!(olap["params"]["end"], end.timestamp());

        let tid = uuid::Uuid::new_v4();
        let tenant_with_code =
            parse_reconciliation_scope("tenant", &format!("{tid}:TENANT_A")).expect("tenant");
        let tenant_olap =
            build_gateway_billable_olap_query(start, end, &tenant_with_code).expect("tenant olap");
        assert_eq!(tenant_olap["params"]["tenant_code"], "TENANT_A");
    }

    #[test]
    fn tenant_code_sample_reads_canonical_data_array_only() {
        let canonical = serde_json::json!({
            "data": [{ "tenant_code": "  TENANT_REAL  " }],
            "total": 1
        });
        assert_eq!(
            extract_tenant_code_from_request_logs_sample(&canonical).as_deref(),
            Some("TENANT_REAL")
        );

        let legacy_items = serde_json::json!({ "items": [{ "tenant_code": "OLD" }] });
        assert_eq!(
            extract_tenant_code_from_request_logs_sample(&legacy_items),
            None
        );

        let legacy_logs = serde_json::json!({ "logs": [{ "tenant_code": "OLD" }] });
        assert_eq!(
            extract_tenant_code_from_request_logs_sample(&legacy_logs),
            None
        );

        let empty = serde_json::json!({ "data": [] });
        assert_eq!(extract_tenant_code_from_request_logs_sample(&empty), None);
    }

    #[tokio::test]
    async fn reconciliation_webhook_enforces_ssrf_and_blocks_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let strict_ssrf = SsrfChecker::new();
        let strict_client = strict_ssrf
            .build_safe_http_client(Duration::from_secs(5), Duration::from_secs(10))
            .expect("safe client");
        let payload = serde_json::json!({"event": "billing.reconciliation.flagged"});

        for blocked in [
            "http://127.0.0.1:8080/hook",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::ffff:127.0.0.1]:8080/hook",
        ] {
            let err =
                send_reconciliation_alert_webhook(&strict_ssrf, &strict_client, blocked, &payload)
                    .await
                    .expect_err("SSRF target must be rejected");
            assert!(err.contains("SSRF blocked"));
        }

        // Redirect response (302) must NOT be followed and must fail as non-2xx:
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
                        b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest\r\nContent-Length: 0\r\n\r\n",
                    )
                    .await;
            }
        });
        let allow_local = SsrfChecker::with_allow_private_and_loopback(true, true);
        let local_client = allow_local
            .build_safe_http_client(Duration::from_secs(5), Duration::from_secs(10))
            .expect("local safe client");
        let err = send_reconciliation_alert_webhook(
            &allow_local,
            &local_client,
            &format!("http://{addr}/hook"),
            &payload,
        )
        .await
        .expect_err("302 redirect must not be followed and must report non-2xx");
        assert!(err.contains("302"));
    }
}

#[cfg(test)]
mod scheduled_reconciliation_audit_tests {
    use super::{Decimal, ReconciliationAuditResult, scheduled_reconciliation_audit};
    use crate::audit::{ActorType, AuditAction, AuditResourceType, AuditStatus};

    fn result() -> ReconciliationAuditResult {
        ReconciliationAuditResult {
            discrepancy_id: uuid::Uuid::nil(),
            reconciliation_date: chrono::NaiveDate::from_ymd_opt(2026, 10, 25).expect("date"),
            scope_type: "system".to_string(),
            scope_id: String::new(),
            billable_call_count: 10,
            upstream_preagg_call_count: 9,
            gateway_call_count: 10,
            error: None,
            loss_ratio: Decimal::new(1, 1),
            loss_ratio_threshold: Decimal::new(5, 2),
            status: "flagged".to_string(),
        }
    }

    #[test]
    fn success_is_system_event_with_summary() {
        let r = result();
        let req = scheduled_reconciliation_audit(Ok(&r), Some(true));
        assert_eq!(req.actor_type, ActorType::System);
        assert!(req.user_id.is_none());
        assert_eq!(req.action, AuditAction::ReconciliationRun);
        assert_eq!(req.resource_type, AuditResourceType::Billing);
        assert_eq!(req.status, AuditStatus::Success);
        let details = req.details.expect("details");
        assert_eq!(details["result_status"], "flagged");
        assert_eq!(details["reconciliation_date"], "2026-10-25");
        assert_eq!(details["alert_sent"], true);
    }

    #[test]
    fn failure_records_truncated_error() {
        let long = "x".repeat(800);
        let req = scheduled_reconciliation_audit(Err(&long), None);
        assert_eq!(req.status, AuditStatus::Failure);
        assert_eq!(req.failure_reason.as_deref(), Some("server_error"));
        assert_eq!(req.error_message.map(|m| m.len()), Some(500));
        assert!(req.resource_id.is_none());
    }
}
