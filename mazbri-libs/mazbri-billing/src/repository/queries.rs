use super::mapping::{map_account_balance_row, map_bill_info};
use super::transactions;
use super::{BillingRepository, PgBillingRepository};
use crate::service::UsageOutboxEvent;
use crate::types::AdjustmentDirection;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mazbri_core::CoreError;
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

/// 仅从 `UUIDv7` 提取确定性的事件发生 UTC 时间（毫秒精度）；非 v7 UUID 一律返回 `None`，
/// 杜绝跨日换分区绕过 `billing_event_dedup(event_id, recorded_at)` 唯一主键的可能。
#[must_use]
pub fn deterministic_recorded_at(event_id: Uuid) -> Option<DateTime<Utc>> {
    if event_id.get_version_num() != 7 {
        return None;
    }
    let ts = event_id.get_timestamp()?;
    let (secs, nanos) = ts.to_unix();
    let secs_i64 = i64::try_from(secs).ok()?;
    DateTime::from_timestamp(secs_i64, nanos)
}

#[async_trait]
impl BillingRepository for PgBillingRepository {
    async fn get_account_id(&self, tenant_id: Uuid) -> Result<Option<Uuid>, CoreError> {
        let result =
            sqlx::query_scalar::<_, Uuid>("SELECT id FROM tenant_accounts WHERE tenant_id = $1")
                .bind(tenant_id)
                .fetch_optional(&*self.read_pool)
                .await
                .map_err(Self::map_error)?;
        Ok(result)
    }
    async fn insert_usage_outbox(&self, event: &UsageOutboxEvent) -> Result<(), CoreError> {
        outbox_insert_query(event)?
            .execute(&*self.pool)
            .await
            .map_err(Self::map_error)?;
        Ok(())
    }
    async fn check_balance(
        &self,
        tenant_id: Uuid,
    ) -> Result<Option<super::AccountBalanceRow>, CoreError> {
        self.get_balance(tenant_id).await
    }
    async fn get_balance(
        &self,
        tenant_id: Uuid,
    ) -> Result<Option<super::AccountBalanceRow>, CoreError> {
        let row = sqlx::query(
            "SELECT balance, credit_limit, available_balance, billing_cycle
             FROM tenant_accounts
             WHERE tenant_id = $1",
        )
        .bind(tenant_id)
        .fetch_optional(&*self.read_pool)
        .await
        .map_err(Self::map_error)?;
        Ok(row.map(|r| map_account_balance_row(&r)))
    }
    async fn list_active_balances(&self, limit: i64) -> Result<Vec<(Uuid, Decimal)>, CoreError> {
        let rows = sqlx::query(
            "SELECT tenant_id, available_balance
             FROM tenant_accounts
             WHERE status = 'active' AND available_balance > 0
             ORDER BY updated_at DESC
             LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&*self.read_pool)
        .await
        .map_err(Self::map_error)?;
        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    r.get::<Uuid, _>("tenant_id"),
                    r.get::<Decimal, _>("available_balance"),
                )
            })
            .collect())
    }
    async fn list_high_balances(
        &self,
        min_available: Decimal,
        limit: i64,
    ) -> Result<Vec<(Uuid, Decimal)>, CoreError> {
        let rows = sqlx::query(
            "SELECT tenant_id, available_balance
             FROM tenant_accounts
             WHERE status = 'active' AND available_balance >= $1
             ORDER BY updated_at ASC
             LIMIT $2",
        )
        .bind(min_available)
        .bind(limit)
        .fetch_all(&*self.read_pool)
        .await
        .map_err(Self::map_error)?;
        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    r.get::<Uuid, _>("tenant_id"),
                    r.get::<Decimal, _>("available_balance"),
                )
            })
            .collect())
    }
    async fn get_bill(
        &self,
        tenant_id: Uuid,
        bill_id: Uuid,
    ) -> Result<Option<crate::service::BillInfo>, CoreError> {
        let row = sqlx::query(
            "SELECT id, tenant_id, status, total_amount, created_at, paid_at
             FROM bills WHERE id = $1 AND tenant_id = $2",
        )
        .bind(bill_id)
        .bind(tenant_id)
        .fetch_optional(&*self.read_pool)
        .await
        .map_err(Self::map_error)?;
        Ok(row.map(|r| map_bill_info(&r)))
    }
    async fn list_bills(
        &self,
        tenant_id: Uuid,
        page_size: i32,
        start_time: Option<i64>,
        end_time: Option<i64>,
        status: Option<&str>,
    ) -> Result<Vec<crate::service::BillInfo>, CoreError> {
        const MAX_PAGE_SIZE: i32 = 100;
        if page_size <= 0 {
            return Err(CoreError::Validation(
                "page_size must be a positive integer".to_string(),
            ));
        }
        if page_size > MAX_PAGE_SIZE {
            return Err(CoreError::Validation(format!(
                "page_size must not exceed {MAX_PAGE_SIZE}"
            )));
        }
        let mut builder = sqlx::QueryBuilder::<sqlx::Postgres>::new(
            "SELECT id, tenant_id, status, total_amount, created_at, paid_at \
             FROM bills \
             WHERE tenant_id = ",
        );
        builder.push_bind(tenant_id);
        if let Some(start) = start_time {
            builder.push(" AND created_at >= to_timestamp(");
            builder.push_bind(start);
            builder.push(")");
        }
        if let Some(end) = end_time {
            builder.push(" AND created_at < to_timestamp(");
            builder.push_bind(end);
            builder.push(")");
        }
        if let Some(s) = status.filter(|s| !s.is_empty()) {
            builder.push(" AND status = ");
            builder.push_bind(s);
        }
        builder.push(" ORDER BY created_at DESC LIMIT ");
        builder.push_bind(i64::from(page_size));
        let rows = builder
            .build()
            .fetch_all(&*self.read_pool)
            .await
            .map_err(Self::map_error)?;
        Ok(rows.into_iter().map(|r| map_bill_info(&r)).collect())
    }
    async fn account_exists(&self, tenant_id: Uuid) -> Result<bool, CoreError> {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tenant_accounts WHERE tenant_id = $1)")
                .bind(tenant_id)
                .fetch_one(&*self.read_pool)
                .await
                .map_err(Self::map_error)?;
        Ok(exists)
    }
    async fn deduct_balance(&self, tenant_id: Uuid, amount: Decimal) -> Result<Decimal, CoreError> {
        transactions::deduct_balance(self, tenant_id, amount).await
    }
    async fn generate_bill(
        &self,
        tenant_id: Uuid,
        period_start: DateTime<Utc>,
        period_end: DateTime<Utc>,
    ) -> Result<Uuid, CoreError> {
        transactions::generate_bill(self, tenant_id, period_start, period_end).await
    }
    async fn create_adjustment(
        &self,
        tenant_id: Uuid,
        amount: Decimal,
        direction: AdjustmentDirection,
        allow_overdraft: bool,
        description: &str,
    ) -> Result<Uuid, CoreError> {
        transactions::create_adjustment(
            self,
            tenant_id,
            amount,
            direction,
            allow_overdraft,
            description,
        )
        .await
    }
}

/// Idempotent outbox insert (`ON CONFLICT (event_id) DO NOTHING`); usable with any executor
/// (pool or transaction). Fingerprint-based transport retries and Redpanda redeliveries share
/// `event_id`, so a duplicate can never create a second charge.
pub(crate) fn outbox_insert_query(
    event: &UsageOutboxEvent,
) -> Result<sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments>, CoreError> {
    if event.billing_result.amount < Decimal::ZERO {
        return Err(CoreError::Validation(format!(
            "Outbox billable_amount must be non-negative, got {}",
            event.billing_result.amount
        )));
    }
    if event.saved_upstream_cost < Decimal::ZERO {
        return Err(CoreError::Validation(format!(
            "Outbox saved_upstream_cost must be non-negative, got {}",
            event.saved_upstream_cost
        )));
    }
    let units = i64::try_from(event.billing_result.units).map_err(|e| {
        CoreError::Validation(format!(
            "Billing units {} exceeds maximum representable value: {}",
            event.billing_result.units, e
        ))
    })?;
    Ok(sqlx::query(
        "INSERT INTO usage_outbox (
            event_id, request_id, tenant_id, account_id, product_id,
            api_endpoint, http_method, response_status, request_size,
            response_size, billing_service_duration_ms, unit_price,
            billable_units, billable_amount, billing_code, trace_parent,
            served_by, saved_upstream_cost
        ) VALUES (
            $1, $2, $3, $4, $5,
            $6, $7, $8, $9,
            $10, $11, $12,
            $13, $14, $15, $16,
            $17, $18
        )
        ON CONFLICT (event_id) DO NOTHING",
    )
    .bind(event.event_id)
    .bind(&event.request_id)
    .bind(event.tenant_id)
    .bind(event.account_id)
    .bind(&event.product_id)
    .bind(&event.api_endpoint)
    .bind(&event.http_method)
    .bind(i32::from(event.response_status))
    .bind(event.request_size)
    .bind(event.response_size)
    .bind(event.billing_service_duration_ms)
    .bind(event.billing_result.unit_price)
    .bind(units)
    .bind(event.billing_result.amount)
    .bind(event.billing_code)
    .bind(&event.trace_parent)
    .bind(event.served_by.as_str())
    .bind(event.saved_upstream_cost))
}

#[cfg(test)]
mod tests {
    use super::{deterministic_recorded_at, outbox_insert_query};
    use crate::calculator::CalculationResult;
    use crate::service::{ServedBy, UsageOutboxEvent};
    use rust_decimal::Decimal;
    use sqlx::Execute;
    use uuid::Uuid;

    #[test]
    fn deterministic_recorded_at_accepts_only_uuid_v7() {
        let v7 = Uuid::now_v7();
        assert!(deterministic_recorded_at(v7).is_some());
        assert!(deterministic_recorded_at(Uuid::new_v4()).is_none());
        assert!(deterministic_recorded_at(Uuid::nil()).is_none());
    }

    #[test]
    fn outbox_insert_query_validates_saved_upstream_cost_and_binds_served_by() {
        let mut ev = UsageOutboxEvent {
            event_id: Uuid::now_v7(),
            request_id: "req-1".to_string(),
            tenant_id: Uuid::now_v7(),
            account_id: None,
            product_id: Some("8000000001".to_string()),
            api_endpoint: "/v1/verify".to_string(),
            http_method: "POST".to_string(),
            response_status: 200,
            request_size: 10,
            response_size: 20,
            billing_service_duration_ms: 5,
            billing_result: CalculationResult {
                amount: Decimal::new(1, 2),
                units: 1,
                unit_price: Decimal::new(1, 2),
                description: "ok".to_string(),
            },
            billing_code: Some(1),
            trace_parent: None,
            served_by: ServedBy::CbproVault,
            saved_upstream_cost: Decimal::new(5, 3),
        };
        let query = outbox_insert_query(&ev).expect("valid outbox query");
        assert!(
            query
                .sql()
                .as_str()
                .contains("served_by, saved_upstream_cost")
        );

        ev.saved_upstream_cost = Decimal::new(-1, 3);
        assert!(outbox_insert_query(&ev).is_err());
    }
}
