use crate::service::{
    BillInfo, BillLineItem, UsageBreakdownItem, UsageOutboxEvent, UsageRecord, UsageSummaryInfo,
};
use crate::types::{AdjustmentDirection, RecordUsageOutcome};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mazbri_core::CoreError;
use rust_decimal::Decimal;
use sqlx::PgPool;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use uuid::Uuid;
pub mod mapping;
pub mod queries;
pub mod transactions;
pub use mapping::AccountBalanceRow;
#[async_trait]
pub trait BillingRepository: Send + Sync + std::fmt::Debug {
    async fn get_account_id(&self, tenant_id: Uuid) -> Result<Option<Uuid>, CoreError>;
    async fn record_usage(&self, record: &UsageRecord) -> Result<i64, CoreError>;
    async fn record_usage_and_charge(
        &self,
        record: &UsageRecord,
    ) -> Result<RecordUsageOutcome, CoreError>;
    async fn insert_usage_outbox(&self, event: &UsageOutboxEvent) -> Result<(), CoreError>;
    async fn check_balance(&self, tenant_id: Uuid) -> Result<Option<AccountBalanceRow>, CoreError>;
    async fn deduct_balance(&self, tenant_id: Uuid, amount: Decimal) -> Result<Decimal, CoreError>;
    async fn get_balance(&self, tenant_id: Uuid) -> Result<Option<AccountBalanceRow>, CoreError>;
    async fn list_active_balances(&self, limit: i64) -> Result<Vec<(Uuid, Decimal)>, CoreError>;
    async fn list_high_balances(
        &self,
        min_available: Decimal,
        limit: i64,
    ) -> Result<Vec<(Uuid, Decimal)>, CoreError>;
    async fn get_bill(&self, tenant_id: Uuid, bill_id: Uuid)
    -> Result<Option<BillInfo>, CoreError>;
    async fn list_bills(
        &self,
        tenant_id: Uuid,
        page_size: i32,
        start_time: Option<i64>,
        end_time: Option<i64>,
        status: Option<&str>,
    ) -> Result<Vec<BillInfo>, CoreError>;
    async fn get_usage_summary(
        &self,
        tenant_id: Uuid,
        start_time: i64,
        end_time: i64,
    ) -> Result<UsageSummaryInfo, CoreError>;
    async fn get_bill_items(
        &self,
        tenant_id: Uuid,
        bill_id: Uuid,
    ) -> Result<Vec<BillLineItem>, CoreError>;
    async fn get_usage_breakdown(
        &self,
        tenant_id: Uuid,
        start_time: i64,
        end_time: i64,
    ) -> Result<Vec<UsageBreakdownItem>, CoreError>;
    async fn generate_bill(
        &self,
        tenant_id: Uuid,
        period_start: DateTime<Utc>,
        period_end: DateTime<Utc>,
    ) -> Result<Uuid, CoreError>;
    async fn account_exists(&self, tenant_id: Uuid) -> Result<bool, CoreError>;
    async fn create_adjustment(
        &self,
        tenant_id: Uuid,
        amount: Decimal,
        direction: AdjustmentDirection,
        allow_overdraft: bool,
        description: &str,
    ) -> Result<Uuid, CoreError>;
}
#[derive(Clone)]
pub struct PgBillingRepository {
    /// Write pool: charge workers, outbox, mutations.
    pool: Arc<PgPool>,
    /// Read pool: balance precheck / reports. May alias write pool when dual-pool is disabled.
    read_pool: Arc<PgPool>,
    /// `usage_records` 按日分区保留天数（可与配置中心缓存共享实时刷新）。
    usage_records_retention_days: Arc<AtomicI32>,
}
impl PgBillingRepository {
    #[must_use]
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self {
            pool: Arc::clone(&pool),
            read_pool: pool,
            usage_records_retention_days: Arc::new(AtomicI32::new(
                crate::rollup::DEFAULT_USAGE_RECORDS_RETENTION_DAYS,
            )),
        }
    }
    /// Separate read/write pools so balance precheck cannot starve behind charge UPDATEs.
    #[must_use]
    pub fn with_pools(write_pool: Arc<PgPool>, read_pool: Arc<PgPool>) -> Self {
        Self {
            pool: write_pool,
            read_pool,
            usage_records_retention_days: Arc::new(AtomicI32::new(
                crate::rollup::DEFAULT_USAGE_RECORDS_RETENTION_DAYS,
            )),
        }
    }
    /// 绑定共享的 `usage_records` 保留天数原子引用（便于配置中心变更即时同步）。
    #[must_use]
    pub fn with_shared_usage_records_retention_days(mut self, days: Arc<AtomicI32>) -> Self {
        self.usage_records_retention_days = days;
        self
    }
    /// 覆盖 `usage_records` 保留期守卫天数（默认 [`crate::rollup::DEFAULT_USAGE_RECORDS_RETENTION_DAYS`]）。
    #[must_use]
    pub fn with_usage_records_retention_days(mut self, retention_days: i32) -> Self {
        self.usage_records_retention_days = Arc::new(AtomicI32::new(retention_days.max(1)));
        self
    }
    #[must_use]
    pub fn usage_records_retention_days(&self) -> i32 {
        self.usage_records_retention_days
            .load(Ordering::Relaxed)
            .max(1)
    }
    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
    #[must_use]
    pub fn read_pool(&self) -> &PgPool {
        &self.read_pool
    }
    fn map_error(e: sqlx::Error) -> CoreError {
        CoreError::Database(e)
    }
}
impl std::fmt::Debug for PgBillingRepository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgBillingRepository")
            .field("pool", &"Arc<PgPool>")
            .finish()
    }
}
