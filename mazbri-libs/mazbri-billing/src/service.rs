use crate::{
    calculator::CalculationResult,
    error::{BillingError, BillingResult},
    metrics::{BILLING_BALANCE_QUERIES_TOTAL, DeductionRecorder},
    repository::{BillingRepository, PgBillingRepository},
    types::{AdjustmentDirection, IntoAdjustmentDirection, RecordUsageOutcome},
};
use chrono::{DateTime, Utc};
use moka::sync::Cache;
use rust_decimal::Decimal;
use serde::Serialize;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct BillingMiddlewareState {
    pub billing_service: Arc<BillingService>,
}

impl BillingMiddlewareState {
    #[must_use]
    pub fn new(billing_service: Arc<BillingService>) -> Self {
        Self { billing_service }
    }
}

#[derive(Debug, Clone)]
pub struct UsageRecord {
    pub event_id: Option<Uuid>,
    pub tenant_id: Uuid,
    pub api_endpoint: String,
    pub response_status: u16,
    pub request_size: i64,
    pub response_size: i64,
    pub billing_service_duration_ms: i32,
    pub billing_result: CalculationResult,
    pub product_id: Option<String>,
    pub billing_code: Option<i16>,
}
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UsageOutboxEvent {
    pub event_id: Uuid,
    pub request_id: String,
    pub tenant_id: Uuid,
    pub account_id: Option<Uuid>,
    pub product_id: Option<String>,
    pub api_endpoint: String,
    pub http_method: String,
    pub response_status: u16,
    pub request_size: i64,
    pub response_size: i64,
    pub billing_service_duration_ms: i32,
    pub billing_result: CalculationResult,
    pub billing_code: Option<i16>,
    /// 网关 billing.enqueue span 的 W3C traceparent，计费 worker 据此挂 span link。
    pub trace_parent: Option<String>,
}
#[derive(Debug, Clone)]
pub struct BillingServiceConfig {
    pub auto_balance_check: bool,
    pub min_balance_ratio: Decimal,
}
impl Default for BillingServiceConfig {
    fn default() -> Self {
        Self {
            auto_balance_check: true,
            min_balance_ratio: Decimal::from_str_exact("0.1")
                .expect("默认最小余额比例是硬编码的有效值"),
        }
    }
}
pub struct BillingService {
    repo: Arc<dyn BillingRepository>,
    pool: Option<Arc<PgPool>>,
    config: BillingServiceConfig,
    account_id_cache: Cache<Uuid, Uuid>,
}
impl std::fmt::Debug for BillingService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BillingService")
            .field("repo", &"Arc<dyn BillingRepository>")
            .field("pool", &self.pool.as_ref().map(|_| "Arc<PgPool>"))
            .field("config", &self.config)
            .field(
                "account_id_cache_entries",
                &self.account_id_cache.entry_count(),
            )
            .finish()
    }
}
impl Clone for BillingService {
    fn clone(&self) -> Self {
        Self {
            repo: self.repo.clone(),
            pool: self.pool.clone(),
            config: self.config.clone(),
            account_id_cache: self.account_id_cache.clone(),
        }
    }
}
impl BillingService {
    pub fn new(repo: Arc<dyn BillingRepository>, config: BillingServiceConfig) -> Self {
        Self {
            repo,
            pool: None,
            config,
            account_id_cache: Cache::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(300))
                .build(),
        }
    }
    #[must_use]
    pub fn with_pgpool(pool: Arc<PgPool>, config: BillingServiceConfig) -> Self {
        Self::with_pgpools(Arc::clone(&pool), pool, config)
    }
    /// 绑定共享的 `usage_records` 保留天数原子引用构造服务（供 mgmt 与配置中心同步）。
    #[must_use]
    pub fn with_pgpool_and_retention(
        pool: Arc<PgPool>,
        config: BillingServiceConfig,
        usage_records_retention_days: Arc<std::sync::atomic::AtomicI32>,
    ) -> Self {
        Self {
            repo: Arc::new(
                PgBillingRepository::with_pools(Arc::clone(&pool), Arc::clone(&pool))
                    .with_shared_usage_records_retention_days(usage_records_retention_days),
            ),
            pool: Some(pool),
            config,
            account_id_cache: Cache::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(300))
                .build(),
        }
    }
    /// Dual-pool constructor: `read_pool` serves balance precheck; `write_pool` serves charges.
    #[must_use]
    pub fn with_pgpools(
        write_pool: Arc<PgPool>,
        read_pool: Arc<PgPool>,
        config: BillingServiceConfig,
    ) -> Self {
        Self {
            repo: Arc::new(PgBillingRepository::with_pools(
                Arc::clone(&write_pool),
                read_pool,
            )),
            pool: Some(write_pool),
            config,
            account_id_cache: Cache::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(300))
                .build(),
        }
    }
    #[must_use]
    pub fn db(&self) -> Option<&PgPool> {
        self.pool.as_deref()
    }
    /// Positive-only `account_id` lookup: `Ok(Some(id))` is cached for 300s;
    /// `Ok(None)` and lookup errors (`Err`) are never cached.
    ///
    /// # Errors
    ///
    /// 数据库访问失败（如连接池获取超时）时返回错误，且不写入缓存。
    pub async fn try_get_account_id(&self, tenant_id: Uuid) -> BillingResult<Option<Uuid>> {
        if let Some(account_id) = self.account_id_cache.get(&tenant_id) {
            return Ok(Some(account_id));
        }
        let account_id = self
            .repo
            .get_account_id(tenant_id)
            .await
            .map_err(BillingError::from)?;
        if let Some(id) = account_id {
            self.account_id_cache.insert(tenant_id, id);
        }
        Ok(account_id)
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn record_usage(&self, record: UsageRecord) -> BillingResult<i64> {
        self.repo
            .record_usage(&record)
            .await
            .map_err(BillingError::from)
    }
    /// Atomically persists `usage_records` (idempotent on mandatory `event_id`) and executes
    /// direct charging in the same transaction.
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn record_usage_and_charge(
        &self,
        record: UsageRecord,
    ) -> BillingResult<RecordUsageOutcome> {
        if record.billing_result.amount < Decimal::ZERO {
            return Err(BillingError::InvalidAmount(format!(
                "Usage billable_amount must be non-negative, got {}",
                record.billing_result.amount
            )));
        }
        let amount = record.billing_result.amount;
        self.repo
            .record_usage_and_charge(&record)
            .await
            .map_err(|e| match e {
                mazbri_core::CoreError::Validation(msg) if msg.contains("Insufficient balance") => {
                    BillingError::InsufficientBalance {
                        required: amount,
                        available: Decimal::ZERO,
                    }
                }
                mazbri_core::CoreError::Validation(msg) => BillingError::InvalidAmount(msg),
                mazbri_core::CoreError::NotFound { .. } => {
                    BillingError::AccountNotFound(record.tenant_id)
                }
                other => BillingError::from(other),
            })
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn enqueue_usage_outbox(&self, event: UsageOutboxEvent) -> BillingResult<()> {
        self.repo
            .insert_usage_outbox(&event)
            .await
            .map_err(BillingError::from)
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn check_balance(
        &self,
        tenant_id: Uuid,
        estimated_cost: Decimal,
    ) -> BillingResult<bool> {
        if estimated_cost < Decimal::ZERO {
            return Err(BillingError::InvalidAmount(format!(
                "estimated_cost must be non-negative, got {estimated_cost}"
            )));
        }
        let row = match self
            .repo
            .check_balance(tenant_id)
            .await
            .map_err(BillingError::from)
        {
            Ok(Some(row)) => row,
            Ok(None) => {
                BILLING_BALANCE_QUERIES_TOTAL
                    .with_label_values(&["not_found"])
                    .inc();
                return Err(BillingError::AccountNotFound(tenant_id));
            }
            Err(error) => {
                BILLING_BALANCE_QUERIES_TOTAL
                    .with_label_values(&["error"])
                    .inc();
                return Err(error);
            }
        };
        let min_required = estimated_cost * self.config.min_balance_ratio;
        let sufficient = row.available_balance >= estimated_cost + min_required;
        BILLING_BALANCE_QUERIES_TOTAL
            .with_label_values(&[if sufficient {
                "sufficient"
            } else {
                "insufficient"
            }])
            .inc();
        Ok(sufficient)
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn deduct_balance(&self, tenant_id: Uuid, amount: Decimal) -> BillingResult<Decimal> {
        if amount < Decimal::ZERO {
            return Err(BillingError::InvalidAmount(format!(
                "Deduction amount must be non-negative, got {amount}"
            )));
        }
        let recorder = DeductionRecorder::new(amount);
        match self
            .repo
            .deduct_balance(tenant_id, amount)
            .await
            .map_err(|e| match e {
                mazbri_core::CoreError::Validation(msg) if msg.contains("Insufficient balance") => {
                    BillingError::InsufficientBalance {
                        required: amount,
                        available: Decimal::ZERO,
                    }
                }
                mazbri_core::CoreError::Validation(msg) => BillingError::InvalidAmount(msg),
                mazbri_core::CoreError::NotFound { .. } => BillingError::AccountNotFound(tenant_id),
                other => BillingError::from(other),
            }) {
            Ok(balance) => {
                recorder.record_success();
                Ok(balance)
            }
            Err(error @ BillingError::InsufficientBalance { .. }) => {
                recorder.record_insufficient();
                Err(error)
            }
            Err(error) => {
                recorder.record_failed();
                Err(error)
            }
        }
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get_balance(&self, tenant_id: Uuid) -> BillingResult<AccountBalance> {
        let row = match self
            .repo
            .get_balance(tenant_id)
            .await
            .map_err(BillingError::from)
        {
            Ok(Some(row)) => {
                BILLING_BALANCE_QUERIES_TOTAL
                    .with_label_values(&["success"])
                    .inc();
                row
            }
            Ok(None) => {
                BILLING_BALANCE_QUERIES_TOTAL
                    .with_label_values(&["not_found"])
                    .inc();
                return Err(BillingError::AccountNotFound(tenant_id));
            }
            Err(error) => {
                BILLING_BALANCE_QUERIES_TOTAL
                    .with_label_values(&["error"])
                    .inc();
                return Err(error);
            }
        };
        Ok(row.into())
    }
    /// Lists up to `limit` (clamped to `1..=50_000`) active accounts with positive available
    /// balance, ordered by most recently updated first.
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn list_active_balances(&self, limit: usize) -> BillingResult<Vec<(Uuid, Decimal)>> {
        let clamped = i64::try_from(limit.clamp(1, 50_000)).unwrap_or(50_000);
        self.repo
            .list_active_balances(clamped)
            .await
            .map_err(BillingError::from)
    }
    /// Lists up to `limit` (clamped to `1..=50_000`) active accounts with
    /// `available_balance >= min_available`, ordered by `updated_at ASC` so the
    /// longest-idle high-balance accounts are refreshed first.
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn list_high_balances(
        &self,
        min_available: Decimal,
        limit: usize,
    ) -> BillingResult<Vec<(Uuid, Decimal)>> {
        let clamped = i64::try_from(limit.clamp(1, 50_000)).unwrap_or(50_000);
        self.repo
            .list_high_balances(min_available, clamped)
            .await
            .map_err(BillingError::from)
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get_bill(
        &self,
        tenant_id: Uuid,
        bill_id: Uuid,
    ) -> BillingResult<Option<BillInfo>> {
        self.repo
            .get_bill(tenant_id, bill_id)
            .await
            .map_err(BillingError::from)
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn list_bills(
        &self,
        tenant_id: Uuid,
        page_size: i32,
        start_time: Option<i64>,
        end_time: Option<i64>,
        status: Option<&str>,
    ) -> BillingResult<Vec<BillInfo>> {
        self.repo
            .list_bills(tenant_id, page_size, start_time, end_time, status)
            .await
            .map_err(BillingError::from)
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get_usage_summary(
        &self,
        tenant_id: Uuid,
        start_time: i64,
        end_time: i64,
    ) -> BillingResult<UsageSummaryInfo> {
        self.repo
            .get_usage_summary(tenant_id, start_time, end_time)
            .await
            .map_err(BillingError::from)
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get_bill_items(
        &self,
        tenant_id: Uuid,
        bill_id: Uuid,
    ) -> BillingResult<Vec<BillLineItem>> {
        self.repo
            .get_bill_items(tenant_id, bill_id)
            .await
            .map_err(|e| match e {
                mazbri_core::CoreError::NotFound { id, .. } => {
                    BillingError::BillNotFound(Uuid::parse_str(&id).unwrap_or(bill_id))
                }
                other => BillingError::from(other),
            })
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get_usage_breakdown(
        &self,
        tenant_id: Uuid,
        start_time: i64,
        end_time: i64,
    ) -> BillingResult<Vec<UsageBreakdownItem>> {
        self.repo
            .get_usage_breakdown(tenant_id, start_time, end_time)
            .await
            .map_err(BillingError::from)
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn generate_bill(
        &self,
        tenant_id: Uuid,
        period_start: DateTime<Utc>,
        period_end: DateTime<Utc>,
    ) -> BillingResult<Uuid> {
        self.repo
            .generate_bill(tenant_id, period_start, period_end)
            .await
            .map_err(|e| match e {
                mazbri_core::CoreError::Billing(msg) => BillingError::Conflict(msg),
                mazbri_core::CoreError::NotFound { .. } => BillingError::AccountNotFound(tenant_id),
                other => BillingError::from(other),
            })
    }
    /// Standard account adjustment (`allow_overdraft = false`: debit adjustments must keep
    /// `balance_after >= -credit_limit`).
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn create_adjustment(
        &self,
        tenant_id: Uuid,
        amount: Decimal,
        direction: impl IntoAdjustmentDirection,
        description: &str,
    ) -> BillingResult<Uuid> {
        let direction = direction.into_adjustment_direction()?;
        self.create_adjustment_with_options(tenant_id, amount, direction, false, description)
            .await
    }
    /// Account adjustment with explicit super-admin reversal overdraft control.
    ///
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn create_adjustment_with_options(
        &self,
        tenant_id: Uuid,
        amount: Decimal,
        direction: AdjustmentDirection,
        allow_overdraft: bool,
        description: &str,
    ) -> BillingResult<Uuid> {
        if amount <= Decimal::ZERO {
            return Err(BillingError::InvalidAmount(format!(
                "Adjustment amount must be greater than zero, got {amount}"
            )));
        }
        self.repo
            .create_adjustment(tenant_id, amount, direction, allow_overdraft, description)
            .await
            .map_err(|e| match e {
                mazbri_core::CoreError::Validation(msg) if msg.contains("Insufficient balance") => {
                    BillingError::InsufficientBalance {
                        required: amount,
                        available: Decimal::ZERO,
                    }
                }
                mazbri_core::CoreError::Validation(msg) => BillingError::InvalidAmount(msg),
                mazbri_core::CoreError::NotFound { .. } => BillingError::AccountNotFound(tenant_id),
                other => BillingError::from(other),
            })
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct AccountBalance {
    pub balance: Decimal,
    pub credit_limit: Decimal,
    pub available: Decimal,
    pub billing_cycle: Option<String>,
}
#[derive(Debug, Clone, Serialize)]
pub struct BillInfo {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub status: String,
    pub total_amount: Decimal,
    pub created_at: DateTime<Utc>,
    pub paid_at: Option<DateTime<Utc>>,
}
#[derive(Debug, Clone, Serialize)]
pub struct UsageSummaryInfo {
    pub total_requests: i64,
    pub total_bytes_in: i64,
    pub total_bytes_out: i64,
    pub total_billing_service_duration_ms: i64,
    pub total_cost: Decimal,
}
#[derive(Debug, Clone, Serialize)]
pub struct BillLineItem {
    pub api_endpoint: String,
    pub call_count: i64,
    pub total_units: i64,
    pub unit_price: Decimal,
    pub total_amount: Decimal,
}
#[derive(Debug, Clone, Serialize)]
pub struct UsageBreakdownItem {
    pub category: String,
    pub request_count: i64,
    pub cost: Decimal,
    pub percentage: f64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::AccountBalanceRow;
    use async_trait::async_trait;
    use mazbri_core::CoreError;
    use std::collections::HashMap;
    use std::str::FromStr;
    use std::sync::Mutex;

    fn dec(s: &str) -> Decimal {
        Decimal::from_str(s).expect("valid decimal")
    }

    #[derive(Debug, Default)]
    struct MockState {
        account_id: Uuid,
        balance: Decimal,
        credit_limit: Decimal,
        next_usage_id: i64,
        usage_by_event: HashMap<Uuid, (i64, Decimal, String)>,
        ledger_events: Vec<(Option<Uuid>, Decimal, String)>,
        extra_accounts: Vec<(Uuid, String, Decimal)>,
        last_list_limit: Option<i64>,
    }

    #[derive(Debug)]
    struct MockBillingRepo {
        tenant_id: Uuid,
        state: Mutex<MockState>,
    }

    impl MockBillingRepo {
        fn new(tenant_id: Uuid, balance: Decimal, credit_limit: Decimal) -> Self {
            Self {
                tenant_id,
                state: Mutex::new(MockState {
                    account_id: Uuid::now_v7(),
                    balance,
                    credit_limit,
                    next_usage_id: 1,
                    usage_by_event: HashMap::new(),
                    ledger_events: Vec::new(),
                    extra_accounts: Vec::new(),
                    last_list_limit: None,
                }),
            }
        }
    }

    #[async_trait]
    impl BillingRepository for MockBillingRepo {
        async fn get_account_id(&self, tenant_id: Uuid) -> Result<Option<Uuid>, CoreError> {
            let st = self.state.lock().expect("lock");
            Ok((tenant_id == self.tenant_id).then_some(st.account_id))
        }

        async fn record_usage(&self, _record: &UsageRecord) -> Result<i64, CoreError> {
            let mut st = self.state.lock().expect("lock");
            let id = st.next_usage_id;
            st.next_usage_id += 1;
            Ok(id)
        }

        async fn record_usage_and_charge(
            &self,
            record: &UsageRecord,
        ) -> Result<RecordUsageOutcome, CoreError> {
            let ev = record
                .event_id
                .filter(|id| !id.is_nil())
                .ok_or_else(|| CoreError::Validation("missing event_id".into()))?;
            let mut st = self.state.lock().expect("lock");
            if let Some(&(uid, amt, ref status)) = st.usage_by_event.get(&ev)
                && status == "charged"
            {
                return Ok(RecordUsageOutcome::SyncCharged {
                    usage_record_id: uid,
                    charge_id: None,
                    charged: amt,
                    new_balance: st.balance,
                });
            }
            let uid = st.next_usage_id;
            st.next_usage_id += 1;
            let amt = record.billing_result.amount;
            if amt.is_zero() {
                st.usage_by_event
                    .insert(ev, (uid, amt, "pending".to_string()));
                return Ok(RecordUsageOutcome::NoCharge {
                    usage_record_id: uid,
                });
            }
            if st.balance + st.credit_limit < amt {
                return Err(CoreError::Validation(format!(
                    "Insufficient balance: required {amt}"
                )));
            }
            st.balance -= amt;
            let new_balance = st.balance;
            st.usage_by_event
                .insert(ev, (uid, amt, "charged".to_string()));
            st.ledger_events.push((Some(ev), amt, "CHARGE".to_string()));
            Ok(RecordUsageOutcome::SyncCharged {
                usage_record_id: uid,
                charge_id: Some(Uuid::now_v7()),
                charged: amt,
                new_balance,
            })
        }

        async fn insert_usage_outbox(&self, _event: &UsageOutboxEvent) -> Result<(), CoreError> {
            Ok(())
        }

        async fn check_balance(
            &self,
            tenant_id: Uuid,
        ) -> Result<Option<AccountBalanceRow>, CoreError> {
            self.get_balance(tenant_id).await
        }

        async fn deduct_balance(
            &self,
            _tenant_id: Uuid,
            amount: Decimal,
        ) -> Result<Decimal, CoreError> {
            if amount < Decimal::ZERO {
                return Err(CoreError::Validation("negative debit".into()));
            }
            let mut st = self.state.lock().expect("lock");
            if st.balance + st.credit_limit < amount {
                return Err(CoreError::Validation("Insufficient balance".into()));
            }
            st.balance -= amount;
            Ok(st.balance)
        }

        async fn get_balance(
            &self,
            tenant_id: Uuid,
        ) -> Result<Option<AccountBalanceRow>, CoreError> {
            if tenant_id != self.tenant_id {
                return Ok(None);
            }
            let st = self.state.lock().expect("lock");
            Ok(Some(AccountBalanceRow {
                balance: st.balance,
                credit_limit: st.credit_limit,
                available_balance: st.balance + st.credit_limit,
                billing_cycle: Some("monthly".to_string()),
            }))
        }

        async fn list_active_balances(
            &self,
            limit: i64,
        ) -> Result<Vec<(Uuid, Decimal)>, CoreError> {
            let mut st = self.state.lock().expect("lock");
            st.last_list_limit = Some(limit);
            let max_items = usize::try_from(limit.max(0)).unwrap_or(0);
            let mut out = Vec::new();
            let primary_avail = st.balance + st.credit_limit;
            if primary_avail > Decimal::ZERO {
                out.push((self.tenant_id, primary_avail));
            }
            for (tid, status, avail) in &st.extra_accounts {
                if status == "active" && *avail > Decimal::ZERO {
                    out.push((*tid, *avail));
                }
            }
            out.truncate(max_items);
            Ok(out)
        }

        async fn list_high_balances(
            &self,
            min_available: Decimal,
            limit: i64,
        ) -> Result<Vec<(Uuid, Decimal)>, CoreError> {
            let mut st = self.state.lock().expect("lock");
            st.last_list_limit = Some(limit);
            let max_items = usize::try_from(limit.max(0)).unwrap_or(0);
            let mut out = Vec::new();
            // Simulate `ORDER BY updated_at ASC`: iterate extra_accounts (older first) then primary.
            for (tid, status, avail) in st.extra_accounts.iter().rev() {
                if status == "active" && *avail >= min_available {
                    out.push((*tid, *avail));
                }
            }
            let primary_avail = st.balance + st.credit_limit;
            if primary_avail >= min_available {
                out.push((self.tenant_id, primary_avail));
            }
            out.truncate(max_items);
            Ok(out)
        }

        async fn get_bill(
            &self,
            _tenant_id: Uuid,
            _bill_id: Uuid,
        ) -> Result<Option<BillInfo>, CoreError> {
            Ok(None)
        }

        async fn list_bills(
            &self,
            _tenant_id: Uuid,
            _page_size: i32,
            _start_time: Option<i64>,
            _end_time: Option<i64>,
            _status: Option<&str>,
        ) -> Result<Vec<BillInfo>, CoreError> {
            Ok(Vec::new())
        }

        async fn get_usage_summary(
            &self,
            _tenant_id: Uuid,
            _start_time: i64,
            _end_time: i64,
        ) -> Result<UsageSummaryInfo, CoreError> {
            Ok(UsageSummaryInfo {
                total_requests: 0,
                total_bytes_in: 0,
                total_bytes_out: 0,
                total_billing_service_duration_ms: 0,
                total_cost: Decimal::ZERO,
            })
        }

        async fn get_bill_items(
            &self,
            _tenant_id: Uuid,
            _bill_id: Uuid,
        ) -> Result<Vec<BillLineItem>, CoreError> {
            Ok(Vec::new())
        }

        async fn get_usage_breakdown(
            &self,
            _tenant_id: Uuid,
            _start_time: i64,
            _end_time: i64,
        ) -> Result<Vec<UsageBreakdownItem>, CoreError> {
            Ok(Vec::new())
        }

        async fn generate_bill(
            &self,
            _tenant_id: Uuid,
            _period_start: DateTime<Utc>,
            _period_end: DateTime<Utc>,
        ) -> Result<Uuid, CoreError> {
            Ok(Uuid::now_v7())
        }

        async fn account_exists(&self, tenant_id: Uuid) -> Result<bool, CoreError> {
            Ok(tenant_id == self.tenant_id)
        }

        async fn create_adjustment(
            &self,
            _tenant_id: Uuid,
            amount: Decimal,
            direction: AdjustmentDirection,
            allow_overdraft: bool,
            _description: &str,
        ) -> Result<Uuid, CoreError> {
            if amount <= Decimal::ZERO {
                return Err(CoreError::Validation("non-positive adjustment".into()));
            }
            let mut st = self.state.lock().expect("lock");
            match direction {
                AdjustmentDirection::Credit => st.balance += amount,
                AdjustmentDirection::Debit => {
                    let after = st.balance - amount;
                    if !allow_overdraft && after < -st.credit_limit {
                        return Err(CoreError::Validation("Insufficient balance".into()));
                    }
                    st.balance = after;
                }
            }
            st.ledger_events
                .push((None, amount, direction.as_str().to_string()));
            Ok(Uuid::now_v7())
        }
    }

    #[tokio::test]
    async fn adjustments_and_sync_record_usage_enforce_invariants() {
        let tenant_id = Uuid::now_v7();
        let repo = Arc::new(MockBillingRepo::new(
            tenant_id,
            dec("1.000000"),
            dec("2.000000"),
        ));
        let svc = BillingService::new(repo.clone(), BillingServiceConfig::default());
        let account_id = svc
            .try_get_account_id(tenant_id)
            .await
            .expect("ok")
            .expect("account");
        assert!(!account_id.is_nil());

        // Positive-only cache: missing tenant is NOT cached
        let missing_tenant = Uuid::now_v7();
        assert!(
            svc.try_get_account_id(missing_tenant)
                .await
                .expect("ok")
                .is_none()
        );
        assert!(svc.account_id_cache.get(&missing_tenant).is_none());

        // Negative deduction rejected
        assert!(matches!(
            svc.deduct_balance(tenant_id, dec("-0.01")).await,
            Err(BillingError::InvalidAmount(_))
        ));

        // Zero or negative adjustment rejected; invalid direction string rejected
        assert!(matches!(
            svc.create_adjustment(tenant_id, Decimal::ZERO, AdjustmentDirection::Credit, "x")
                .await,
            Err(BillingError::InvalidAmount(_))
        ));
        assert!(matches!(
            svc.create_adjustment(tenant_id, dec("1"), "INVALID", "x")
                .await,
            Err(BillingError::InvalidConfig(_))
        ));

        // Debit beyond -credit_limit (-2.000000) rejected without super-admin override
        assert!(matches!(
            svc.create_adjustment(tenant_id, dec("3.000001"), AdjustmentDirection::Debit, "x")
                .await,
            Err(BillingError::InsufficientBalance { .. })
        ));

        // Super-admin reversal override succeeds
        svc.create_adjustment_with_options(
            tenant_id,
            dec("3.000001"),
            AdjustmentDirection::Debit,
            true,
            "super-admin reversal",
        )
        .await
        .expect("reversal succeeds");
        assert_eq!(
            svc.get_balance(tenant_id).await.expect("bal").balance,
            dec("-2.000001")
        );

        // Credit back to positive and test idempotent sync record_usage_and_charge
        svc.create_adjustment(tenant_id, dec("5.000001"), "CREDIT", "topup")
            .await
            .expect("credit");
        let ev = Uuid::now_v7();
        let rec = UsageRecord {
            event_id: Some(ev),
            tenant_id,
            api_endpoint: "/v1/check".to_string(),
            response_status: 200,
            request_size: 10,
            response_size: 20,
            billing_service_duration_ms: 3,
            billing_result: CalculationResult {
                amount: dec("0.001000"),
                units: 1,
                unit_price: dec("0.001000"),
                description: "1 call".to_string(),
            },
            product_id: Some("8000000001".to_string()),
            billing_code: Some(0),
        };
        let first = svc
            .record_usage_and_charge(rec.clone())
            .await
            .expect("first sync charge");
        let second = svc
            .record_usage_and_charge(rec)
            .await
            .expect("idempotent retry");
        assert_eq!(
            svc.get_balance(tenant_id).await.expect("bal").balance,
            dec("2.999000")
        );
        match (first, second) {
            (
                RecordUsageOutcome::SyncCharged {
                    new_balance: b1, ..
                },
                RecordUsageOutcome::SyncCharged {
                    new_balance: b2, ..
                },
            ) => assert_eq!(b1, b2),
            other => panic!("unexpected outcomes: {other:?}"),
        }
    }

    #[tokio::test]
    async fn list_active_balances_clamps_limit_and_filters_active_positive() {
        let primary = Uuid::now_v7();
        let active_positive = Uuid::now_v7();
        let active_zero = Uuid::now_v7();
        let suspended_positive = Uuid::now_v7();
        let repo = Arc::new(MockBillingRepo::new(primary, dec("10.00"), dec("5.00")));
        {
            let mut st = repo.state.lock().expect("lock");
            st.extra_accounts = vec![
                (active_positive, "active".to_string(), dec("100.50")),
                (active_zero, "active".to_string(), Decimal::ZERO),
                (suspended_positive, "suspended".to_string(), dec("500.00")),
            ];
        }
        let svc = BillingService::new(repo.clone(), BillingServiceConfig::default());

        let clamped_low = svc.list_active_balances(0).await.expect("list ok");
        assert_eq!(repo.state.lock().expect("lock").last_list_limit, Some(1));
        assert_eq!(clamped_low.len(), 1);

        let all = svc.list_active_balances(99_999).await.expect("list ok");
        assert_eq!(
            repo.state.lock().expect("lock").last_list_limit,
            Some(50_000)
        );
        assert_eq!(
            all,
            vec![(primary, dec("15.00")), (active_positive, dec("100.50"))]
        );
    }

    #[tokio::test]
    async fn list_high_balances_filters_threshold_and_prioritizes_oldest_idle() {
        let primary_recent = Uuid::now_v7();
        let active_low = Uuid::now_v7();
        let active_high_newer = Uuid::now_v7();
        let active_high_oldest = Uuid::now_v7();
        let suspended_high = Uuid::now_v7();
        let repo = Arc::new(MockBillingRepo::new(
            primary_recent,
            dec("800.00"),
            Decimal::ZERO,
        ));
        {
            let mut st = repo.state.lock().expect("lock");
            st.extra_accounts = vec![
                (active_high_newer, "active".to_string(), dec("600.00")),
                (active_low, "active".to_string(), dec("499.99")),
                (suspended_high, "suspended".to_string(), dec("999.00")),
                (active_high_oldest, "active".to_string(), dec("500.00")),
            ];
        }
        let svc = BillingService::new(repo.clone(), BillingServiceConfig::default());

        let top2 = svc
            .list_high_balances(dec("500"), 2)
            .await
            .expect("list high ok");
        assert_eq!(repo.state.lock().expect("lock").last_list_limit, Some(2));
        assert_eq!(
            top2,
            vec![
                (active_high_oldest, dec("500.00")),
                (active_high_newer, dec("600.00")),
            ]
        );

        let all = svc
            .list_high_balances(dec("500"), 100)
            .await
            .expect("list high all ok");
        assert_eq!(
            all,
            vec![
                (active_high_oldest, dec("500.00")),
                (active_high_newer, dec("600.00")),
                (primary_recent, dec("800.00")),
            ]
        );
    }
}
