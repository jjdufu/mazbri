mod calculator;
pub mod charge_publisher;
mod error;
mod metrics;
mod pipeline_health;
mod reconcile;
mod repository;
pub mod rollup;
mod service;
mod types;
mod usage_events;
mod usage_outbox_worker;
pub use calculator::{BillingCalculator, CalculationResult, RateConfig};
pub use charge_publisher::{
    BillingChargePublisher, BillingChargesKafkaConfig, ChargeHealPublisher, ChargeReceipt,
    ChargeReceiptSource, DirectChargeReceiptInput,
};
pub use error::{BillingError, BillingResult as Result};
use mazbri_auth as _;
use mazbri_core::CoreError;
pub use metrics::{DeductionRecorder, register_billing_metrics};
pub use pipeline_health::{PipelineHealthConfig, PipelineHealthJob};
pub use reconcile::{
    ReconcileConfig, ReconcileJob, validate_clickhouse_charges_table_ident,
    validate_clickhouse_table_ident,
};
pub use repository::queries::deterministic_recorded_at;
pub use repository::{AccountBalanceRow, BillingRepository, PgBillingRepository};
pub use service::{
    AccountBalance, BillInfo, BillingMiddlewareState, BillingService, BillingServiceConfig,
    UsageOutboxEvent,
};
pub use types::{AdjustmentDirection, IntoAdjustmentDirection, QueueConfig};
pub use usage_events::{
    UsageEventConsumer, UsageEventProducer, UsageEventProducerHandles, UsageEventsConfig,
};
pub use usage_outbox_worker::UsageOutboxWorker;
impl From<BillingError> for CoreError {
    fn from(err: BillingError) -> Self {
        match err {
            BillingError::InsufficientBalance { .. } => CoreError::InsufficientBalance {
                required: err.to_string(),
                available: String::new(),
            },
            BillingError::Core(e) => e,
            _ => CoreError::Internal(err.to_string()),
        }
    }
}
