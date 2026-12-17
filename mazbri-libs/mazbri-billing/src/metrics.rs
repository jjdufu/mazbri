use mazbri_core::metrics::{MetricsBuilder, REGISTRY, register_collector_once};
use prometheus::Error as PrometheusError;
use prometheus::{CounterVec, HistogramVec, IntGaugeVec};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::sync::LazyLock;
use tracing::warn;
pub static BILLING_BALANCE_QUERIES_TOTAL: LazyLock<CounterVec> = LazyLock::new(|| {
    MetricsBuilder::new().counter(
        "billing_balance_queries_total",
        "Total number of balance query operations",
        &["result"],
    )
});
pub static BILLING_DEDUCTIONS_TOTAL: LazyLock<CounterVec> = LazyLock::new(|| {
    MetricsBuilder::new().counter(
        "billing_deductions_total",
        "Total number of deduction operations",
        &["result"],
    )
});
pub static BILLING_DEDUCTION_AMOUNTS: LazyLock<HistogramVec> = LazyLock::new(|| {
    MetricsBuilder::new().histogram(
        "billing_deduction_amounts",
        "Distribution of deduction amounts",
        vec![0.001, 0.01, 0.1, 1.0, 10.0, 100.0, 1000.0],
        &[],
    )
});
pub static BILLING_RECHARGES_TOTAL: LazyLock<CounterVec> = LazyLock::new(|| {
    MetricsBuilder::new().counter(
        "billing_recharges_total",
        "Total number of recharge operations by payment method",
        &["method"],
    )
});
/// 计费链路积压：`stage`=outbox|queue，统计 pending/processing/failed（待重试）条数。
pub static BILLING_OUTBOX_PENDING: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    MetricsBuilder::new().gauge_vec(
        "billing_outbox_pending",
        "Unprocessed billing pipeline rows (pending, processing, failed awaiting retry) by stage",
        &["stage"],
    )
});
/// Redpanda `mazbri-usage-events` 各分区未消费滞后量（`high_watermark - next_offset`）。
pub static BILLING_USAGE_EVENTS_LAG: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    MetricsBuilder::new().gauge_vec(
        "billing_usage_events_lag",
        "Unconsumed Redpanda usage-event records (high_watermark - next_offset) by partition",
        &["partition"],
    )
});
/// 最老未处理记录年龄（秒，`now() - created_at`），无积压时为 0。
pub static BILLING_OLDEST_PENDING_AGE_SECONDS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    MetricsBuilder::new().gauge_vec(
        "billing_oldest_pending_age_seconds",
        "Age in seconds of the oldest unprocessed billing pipeline row by stage",
        &["stage"],
    )
});
/// 死信条数（`status = 'dead_letter'`）。
pub static BILLING_DEAD_LETTERS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    MetricsBuilder::new().gauge_vec(
        "billing_dead_letters",
        "Dead-lettered billing pipeline rows by stage",
        &["stage"],
    )
});
/// 扣费失败（单条扣费路径），`reason` 取 [`ChargeFailureReason`]。
pub static BILLING_CHARGE_FAILURES_TOTAL: LazyLock<CounterVec> = LazyLock::new(|| {
    MetricsBuilder::new().counter(
        "billing_charge_failures_total",
        "Charge queue item failures by bounded reason",
        &["reason"],
    )
});
/// 请求入队（`usage_charge_queue.created_at`）到入账完成的延迟。
pub static BILLING_CHARGE_LAG_SECONDS: LazyLock<HistogramVec> = LazyLock::new(|| {
    MetricsBuilder::new().histogram(
        "billing_charge_lag_seconds",
        "Latency from charge enqueue to ledger commit",
        vec![
            0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0,
        ],
        &[],
    )
});
pub static BILLING_CHARGE_BATCH_TOTAL: LazyLock<CounterVec> = LazyLock::new(|| {
    MetricsBuilder::new().counter(
        "billing_charge_batch_total",
        "Tenant-grouped charge batch outcomes",
        &["result"],
    )
});
pub static BILLING_CHARGE_BATCH_ITEMS: LazyLock<CounterVec> = LazyLock::new(|| {
    MetricsBuilder::new().counter(
        "billing_charge_batch_items_total",
        "Charge queue items processed via tenant-grouped batches",
        &["result"],
    )
});
/// 已发布至 Redpanda `mazbri-billing-charges` 的实扣凭证总数（`source`: `direct` | `heal`）。
pub static BILLING_CHARGE_PUBLISH_TOTAL: LazyLock<CounterVec> = LazyLock::new(|| {
    MetricsBuilder::new().counter(
        "billing_charge_publish_total",
        "Billing charge receipts published to Redpanda by source",
        &["source"],
    )
});
/// 实扣凭证发布失败总数（`reason`: `queue_full` | `lsn_query` | `produce` | `connect` | `closed` | `wal_timeout`）。
pub static BILLING_CHARGE_PUBLISH_FAILED_TOTAL: LazyLock<CounterVec> = LazyLock::new(|| {
    MetricsBuilder::new().counter(
        "billing_charge_publish_failed_total",
        "Billing charge receipt publish failures by reason",
        &["reason"],
    )
});
/// 扣费事务去重窗守卫拒绝总数（`reason`: `invalid_event_id` | `dedup_window_expired`）。
pub static BILLING_DEDUP_GUARD_REJECTED_TOTAL: LazyLock<CounterVec> = LazyLock::new(|| {
    MetricsBuilder::new().counter(
        "billing_dedup_guard_rejected_total",
        "Billing events rejected by the dedup retention window / UUIDv7 transaction guard",
        &["reason"],
    )
});
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn register_billing_metrics() -> Result<(), PrometheusError> {
    register_collector_once(&REGISTRY, Box::new(BILLING_BALANCE_QUERIES_TOTAL.clone()))?;
    register_collector_once(&REGISTRY, Box::new(BILLING_DEDUCTIONS_TOTAL.clone()))?;
    register_collector_once(&REGISTRY, Box::new(BILLING_DEDUCTION_AMOUNTS.clone()))?;
    register_collector_once(&REGISTRY, Box::new(BILLING_RECHARGES_TOTAL.clone()))?;
    register_collector_once(&REGISTRY, Box::new(BILLING_OUTBOX_PENDING.clone()))?;
    register_collector_once(&REGISTRY, Box::new(BILLING_USAGE_EVENTS_LAG.clone()))?;
    register_collector_once(
        &REGISTRY,
        Box::new(BILLING_OLDEST_PENDING_AGE_SECONDS.clone()),
    )?;
    register_collector_once(&REGISTRY, Box::new(BILLING_DEAD_LETTERS.clone()))?;
    register_collector_once(&REGISTRY, Box::new(BILLING_CHARGE_FAILURES_TOTAL.clone()))?;
    register_collector_once(&REGISTRY, Box::new(BILLING_CHARGE_LAG_SECONDS.clone()))?;
    register_collector_once(&REGISTRY, Box::new(BILLING_CHARGE_BATCH_TOTAL.clone()))?;
    register_collector_once(&REGISTRY, Box::new(BILLING_CHARGE_BATCH_ITEMS.clone()))?;
    register_collector_once(&REGISTRY, Box::new(BILLING_CHARGE_PUBLISH_TOTAL.clone()))?;
    register_collector_once(
        &REGISTRY,
        Box::new(BILLING_CHARGE_PUBLISH_FAILED_TOTAL.clone()),
    )?;
    register_collector_once(
        &REGISTRY,
        Box::new(BILLING_DEDUP_GUARD_REJECTED_TOTAL.clone()),
    )?;
    Ok(())
}
/// 扣费失败原因（有限枚举，直接作为 Prom 标签）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChargeFailureReason {
    InsufficientBalance,
    AccountNotFound,
    Database,
}

impl ChargeFailureReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InsufficientBalance => "insufficient_balance",
            Self::AccountNotFound => "account_not_found",
            Self::Database => "database",
        }
    }
}

pub fn record_charge_failure(reason: ChargeFailureReason) {
    BILLING_CHARGE_FAILURES_TOTAL
        .with_label_values(&[reason.as_str()])
        .inc();
}

/// 优先从 `UUIDv7` `event_id` 提取事件产生时间，非时序 UUID 回退到传入的 `fallback`（如 Kafka record timestamp / outbox `created_at`）。
#[must_use]
pub fn event_enqueued_at(
    event_id: uuid::Uuid,
    fallback: chrono::DateTime<chrono::Utc>,
) -> chrono::DateTime<chrono::Utc> {
    if let Some(ts) = event_id.get_timestamp() {
        let (secs, nanos) = ts.to_unix();
        if let Ok(secs_i64) = i64::try_from(secs)
            && let Some(dt) = chrono::DateTime::from_timestamp(secs_i64, nanos)
        {
            return dt;
        }
    }
    fallback
}

/// 入账完成时记录 `now - enqueued_at`；时钟回拨得到的负值按 0 记。
pub fn record_charge_lag(enqueued_at: chrono::DateTime<chrono::Utc>) {
    let lag_ms = (chrono::Utc::now() - enqueued_at).num_milliseconds().max(0);
    BILLING_CHARGE_LAG_SECONDS
        .with_label_values(&["" as &str; 0])
        .observe(mazbri_core::num::i64_to_f64(lag_ms) / 1000.0);
}

/// 优先按 `UUIDv7` `event_id` 时间戳记录入账延迟，非 `UUIDv7` 回退至 `fallback`。
pub fn record_charge_lag_for_event(event_id: uuid::Uuid, fallback: chrono::DateTime<chrono::Utc>) {
    record_charge_lag(event_enqueued_at(event_id, fallback));
}

pub(crate) const DIRECT_CHARGE_SPAN_LINK_CHUNK: usize = 128;

/// 将大批次请求的 W3C `traceparent` 按 `<= 128` 条分片挂载到 `billing.direct_charge_batch`
/// Span Links（主 span 挂首片，其余每片挂子 span），确保单批 500 条请求 100% 可反查。
pub(crate) fn attach_chunked_direct_charge_links(
    batch_span: &tracing::Span,
    traceparents: &[&str],
    batch_len: usize,
) {
    let mut chunks = traceparents.chunks(DIRECT_CHARGE_SPAN_LINK_CHUNK);
    if let Some(first) = chunks.next() {
        mazbri_core::trace_spans::add_links(batch_span, first.iter().copied());
    }
    let total_chunks = traceparents.len().div_ceil(DIRECT_CHARGE_SPAN_LINK_CHUNK);
    for (idx, chunk) in chunks.enumerate() {
        let link_span = tracing::info_span!(
            parent: batch_span,
            "billing.direct_charge_batch",
            batch = batch_len,
            link_chunk = idx + 1,
            link_chunks = total_chunks
        );
        mazbri_core::trace_spans::add_links(&link_span, chunk.iter().copied());
        let _entered = link_span.enter();
    }
}

pub struct DeductionRecorder {
    /// Histogram sample only. Ledger math must stay on [`Decimal`]; Prometheus needs f64.
    amount: f64,
}

impl DeductionRecorder {
    /// Record a deduction amount for metrics.
    ///
    /// Accepts [`Decimal`] so callers never string-parse money or `unwrap_or(0.0)`.
    /// Out-of-range values saturate (with a warning) instead of silently becoming zero.
    #[must_use]
    pub fn new(amount: Decimal) -> Self {
        Self {
            amount: decimal_to_histogram_f64(amount),
        }
    }

    pub fn record_success(&self) {
        BILLING_DEDUCTIONS_TOTAL
            .with_label_values(&["success"])
            .inc();
        BILLING_DEDUCTION_AMOUNTS
            .with_label_values(&["" as &str; 0])
            .observe(self.amount);
    }

    pub fn record_insufficient(&self) {
        BILLING_DEDUCTIONS_TOTAL
            .with_label_values(&["insufficient"])
            .inc();
    }

    pub fn record_failed(&self) {
        BILLING_DEDUCTIONS_TOTAL
            .with_label_values(&["failed"])
            .inc();
    }
}

/// Convert money to f64 for Prometheus histograms only (never for balance/ledger updates).
///
/// - Prefer exact [`ToPrimitive::to_f64`].
/// - On overflow/underflow: saturate to `f64::{MAX,MIN}` and warn — never map a non-zero
///   amount to `0.0` (that hid real charges in metrics).
pub fn decimal_to_histogram_f64(amount: Decimal) -> f64 {
    if let Some(value) = amount.to_f64() {
        return value;
    }
    warn!(
        %amount,
        "billing Decimal amount does not fit f64 for metrics; saturating histogram sample"
    );
    if amount.is_sign_negative() {
        f64::MIN
    } else {
        f64::MAX
    }
}
