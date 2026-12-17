//! 计费链路对账与明细（6.1）的有界只读查询。
//! 积压、年龄、失败与入账延迟趋势由 billing 自身指标提供，不在此计算。
//!
//! 漏斗契约（step07）：每段 `{ key, name, count, ratio_from_prev?, failed }`，
//! 顶层带 `mode`（`sync_pass_through` | `async_funnel`）与 `window`；
//! 禁止无 `mode` 的误导 100% 平线「漏斗转化」。

pub use crate::handlers::types::{FailureQueueKind, OpsRange};
use crate::repositories::billing_ops as repo;
use crate::services::billing::BillingError;
use chrono::{DateTime, Duration, Utc};
use moka::Expiry;
use moka::future::Cache;
use serde::Serialize;
use sqlx::PgPool;
use std::sync::LazyLock;
use std::time::{Duration as StdDuration, Instant};
use tracing::error;

#[must_use]
const fn billing_funnel_cache_ttl(range: OpsRange) -> StdDuration {
    match range {
        OpsRange::M1 | OpsRange::M5 => StdDuration::from_secs(5),
        OpsRange::M15 | OpsRange::M30 | OpsRange::H1 => StdDuration::from_secs(10),
        OpsRange::H3 | OpsRange::H6 | OpsRange::H12 | OpsRange::H24 => StdDuration::from_secs(30),
        OpsRange::D3 | OpsRange::D7 | OpsRange::D15 | OpsRange::D30 => StdDuration::from_secs(120),
    }
}

#[derive(Debug, Clone, Copy)]
struct CachedFunnelSnapshot {
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    counts: repo::FunnelCounts,
}

struct UsageFunnelExpiry;

impl Expiry<OpsRange, CachedFunnelSnapshot> for UsageFunnelExpiry {
    fn expire_after_create(
        &self,
        key: &OpsRange,
        _value: &CachedFunnelSnapshot,
        _created_at: Instant,
    ) -> Option<StdDuration> {
        Some(billing_funnel_cache_ttl(*key))
    }
}

static USAGE_FUNNEL_CACHE: LazyLock<Cache<OpsRange, CachedFunnelSnapshot>> = LazyLock::new(|| {
    Cache::builder()
        .max_capacity(32)
        .expire_after(UsageFunnelExpiry)
        .build()
});

/// 将漏斗起点对齐至整分钟（`<= 24h`）或整小时（`3d–30d`），确保汇总桶与响应窗口严格一致。
#[must_use]
pub fn aligned_funnel_start(range: OpsRange, end: DateTime<Utc>) -> DateTime<Utc> {
    let raw = range.since(end);
    if range.seconds() <= 86_400 {
        mazbri_billing::rollup::floor_utc_minute(raw)
    } else {
        mazbri_billing::rollup::floor_utc_hour(raw)
    }
}

impl OpsRange {
    #[must_use]
    pub const fn seconds(self) -> i64 {
        match self {
            Self::M1 => 60,
            Self::M5 => 300,
            Self::M15 => 900,
            Self::M30 => 1_800,
            Self::H1 => 3_600,
            Self::H3 => 10_800,
            Self::H6 => 21_600,
            Self::H12 => 43_200,
            Self::H24 => 86_400,
            Self::D3 => 259_200,
            Self::D7 => 604_800,
            Self::D15 => 1_296_000,
            Self::D30 => 2_592_000,
        }
    }

    #[must_use]
    pub fn since(self, now: DateTime<Utc>) -> DateTime<Utc> {
        now - Duration::seconds(self.seconds())
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::M1 => "近 1 分钟",
            Self::M5 => "近 5 分钟",
            Self::M15 => "近 15 分钟",
            Self::M30 => "近 30 分钟",
            Self::H1 => "近 1 小时",
            Self::H3 => "近 3 小时",
            Self::H6 => "近 6 小时",
            Self::H12 => "近 12 小时",
            Self::H24 => "近 24 小时",
            Self::D3 => "近 3 日",
            Self::D7 => "近 7 日",
            Self::D15 => "近 15 日",
            Self::D30 => "近 30 日",
        }
    }
}

/// 漏斗/管道健康时间窗（绝对起止 + 语义）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FunnelWindow {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub semantics: &'static str,
    pub label: String,
}

pub const FUNNEL_WINDOW_SEMANTICS: &str = "window";
pub const FUNNEL_MODE_SYNC_PASS_THROUGH: &str = "sync_pass_through";
pub const FUNNEL_MODE_ASYNC_FUNNEL: &str = "async_funnel";

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct FunnelStage {
    pub key: &'static str,
    pub name: &'static str,
    pub count: i64,
    /// 相对上一段的转化率（本段 / 上一段）；首段为 `null`；上一段为 0 时亦为 `null`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ratio_from_prev: Option<f64>,
    pub failed: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BillingFunnelPg {
    pub window: FunnelWindow,
    pub stages: Vec<FunnelStage>,
    /// `sync_pass_through`：各段计数无跌落且无失败 → UI 展示管道健康/无堆积，非假漏斗。
    /// `async_funnel`：存在跌落或失败 → 适用经典漏斗转化语义。
    pub mode: &'static str,
    pub outbox_by_status: Vec<repo::StatusCount>,
    pub charge_failures: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct BillingFailuresParams {
    pub range: OpsRange,
    pub limit: u32,
    pub failed_offset: u32,
    pub dlq_offset: u32,
    pub queue: Option<FailureQueueKind>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BillingFailures {
    pub limit: i64,
    pub offset: i64,
    pub failed_offset: i64,
    pub dlq_offset: i64,
    /// 时间窗内失败记录总数（分页用）。
    pub failures_total: i64,
    /// 时间窗内死信总数（分页用）。
    pub dead_letters_total: i64,
    pub failures: Vec<repo::ChargeFailureRow>,
    pub dead_letters: Vec<repo::DeadLetterRow>,
}

fn db_err(context: &'static str) -> impl FnOnce(sqlx::Error) -> BillingError {
    move |e| {
        error!(error = %e, context, "billing ops query failed");
        BillingError::Database
    }
}

fn failed_statuses(rows: &[repo::StatusCount]) -> i64 {
    rows.iter()
        .filter(|r| r.status == "failed" || r.status == "dead_letter")
        .map(|r| r.count)
        .sum()
}

fn ratio_from_prev(prev: i64, curr: i64) -> Option<f64> {
    if prev <= 0 {
        None
    } else {
        Some(mazbri_core::num::i64_to_f64(curr) / mazbri_core::num::i64_to_f64(prev))
    }
}

/// 由各段计数与失败判定展示模式：无跌落且无失败 → 管道健康（同步直通观感）。
#[must_use]
pub fn detect_funnel_mode(stages: &[FunnelStage], charge_failures: i64) -> &'static str {
    let has_drop = stages.windows(2).any(|w| w[1].count < w[0].count);
    let stage_failed = stages.iter().any(|s| s.failed > 0);
    if has_drop || stage_failed || charge_failures > 0 {
        FUNNEL_MODE_ASYNC_FUNNEL
    } else {
        FUNNEL_MODE_SYNC_PASS_THROUGH
    }
}

/// PG 段漏斗：`outbox` → `ledger`。
///
/// `failed`：outbox 取状态合计中的 `failed` + `dead_letter`；ledger 段挂
/// `charge_failures`（入账失败未进入 ledger）。
#[must_use]
pub fn funnel_stages(
    outbox: i64,
    ledger: i64,
    outbox_failed: i64,
    charge_failures: i64,
) -> Vec<FunnelStage> {
    vec![
        FunnelStage {
            key: "outbox",
            name: "usage_outbox",
            count: outbox,
            ratio_from_prev: None,
            failed: outbox_failed,
        },
        FunnelStage {
            key: "ledger",
            name: "ledger_entries",
            count: ledger,
            ratio_from_prev: ratio_from_prev(outbox, ledger),
            failed: charge_failures,
        },
    ]
}

/// # Errors
///
/// 数据库查询失败时返回 [`BillingError`]。
pub async fn billing_funnel_pg(
    pool: &PgPool,
    range: OpsRange,
) -> Result<BillingFunnelPg, BillingError> {
    let is_short_medium = range.seconds() <= 86_400;
    let snapshot = Box::pin(USAGE_FUNNEL_CACHE.try_get_with(range, async {
        let end = Utc::now();
        let start = aligned_funnel_start(range, end);
        let counts = Box::pin(repo::funnel_usage_and_ledger_counts(
            pool,
            is_short_medium,
            start,
            end,
        ))
        .await
        .map_err(db_err("usage_funnel"))?;
        Ok::<CachedFunnelSnapshot, BillingError>(CachedFunnelSnapshot { start, end, counts })
    }))
    .await
    .map_err(|_| BillingError::Database)?;

    let start = snapshot.start;
    let end = snapshot.end;
    let (outbox, failures, unrecorded_outbox) = tokio::try_join!(
        async {
            repo::outbox_by_status(pool, start)
                .await
                .map_err(db_err("usage_outbox"))
        },
        async {
            repo::charge_failure_count(pool, start)
                .await
                .map_err(db_err("charge_failures"))
        },
        async {
            repo::unrecorded_inflight_outbox_count(pool, start)
                .await
                .map_err(db_err("usage_outbox_dedup"))
        },
    )?;
    let outbox_total = snapshot
        .counts
        .usage_count
        .saturating_add(unrecorded_outbox);
    let stages = funnel_stages(
        outbox_total,
        snapshot.counts.ledger_count,
        failed_statuses(&outbox),
        failures,
    );
    let mode = detect_funnel_mode(&stages, failures);
    Ok(BillingFunnelPg {
        window: FunnelWindow {
            start,
            end,
            semantics: FUNNEL_WINDOW_SEMANTICS,
            label: range.label().to_string(),
        },
        stages,
        mode,
        outbox_by_status: outbox,
        charge_failures: failures,
    })
}

/// # Errors
///
/// 数据库查询失败时返回 [`BillingError::Database`]。
pub async fn billing_failures(
    pool: &PgPool,
    params: BillingFailuresParams,
) -> Result<BillingFailures, BillingError> {
    let since = params.range.since(Utc::now());
    let limit = i64::from(params.limit.clamp(1, 200));
    let failed_page = repo::Page {
        limit,
        offset: i64::from(params.failed_offset),
    };
    let dlq_page = repo::Page {
        limit,
        offset: i64::from(params.dlq_offset),
    };
    match params.queue {
        Some(FailureQueueKind::Failures) => {
            let (failures_total, failures) = tokio::try_join!(
                async {
                    repo::charge_failure_count(pool, since)
                        .await
                        .map_err(db_err("charge_failures"))
                },
                async {
                    repo::recent_charge_failures(pool, since, failed_page)
                        .await
                        .map_err(db_err("charge_failures"))
                },
            )?;
            Ok(BillingFailures {
                limit,
                offset: failed_page.offset,
                failed_offset: failed_page.offset,
                dlq_offset: dlq_page.offset,
                failures_total,
                dead_letters_total: 0,
                failures,
                dead_letters: Vec::new(),
            })
        }
        Some(FailureQueueKind::DeadLetters) => {
            let (dead_letters_total, dead_letters) = tokio::try_join!(
                async {
                    repo::dead_letter_count(pool, since)
                        .await
                        .map_err(db_err("dead_letters"))
                },
                async {
                    repo::recent_dead_letters(pool, since, dlq_page)
                        .await
                        .map_err(db_err("dead_letters"))
                },
            )?;
            Ok(BillingFailures {
                limit,
                offset: dlq_page.offset,
                failed_offset: failed_page.offset,
                dlq_offset: dlq_page.offset,
                failures_total: 0,
                dead_letters_total,
                failures: Vec::new(),
                dead_letters,
            })
        }
        None => {
            let (failures_total, dead_letters_total, failures, dead_letters) = tokio::try_join!(
                async {
                    repo::charge_failure_count(pool, since)
                        .await
                        .map_err(db_err("charge_failures"))
                },
                async {
                    repo::dead_letter_count(pool, since)
                        .await
                        .map_err(db_err("dead_letters"))
                },
                async {
                    repo::recent_charge_failures(pool, since, failed_page)
                        .await
                        .map_err(db_err("charge_failures"))
                },
                async {
                    repo::recent_dead_letters(pool, since, dlq_page)
                        .await
                        .map_err(db_err("dead_letters"))
                },
            )?;
            Ok(BillingFailures {
                limit,
                offset: failed_page.offset,
                failed_offset: failed_page.offset,
                dlq_offset: dlq_page.offset,
                failures_total,
                dead_letters_total,
                failures,
                dead_letters,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn funnel_ratios_and_ratios_are_stable() {
        let s = funnel_stages(10, 8, 1, 3);
        assert_eq!(
            s.iter().map(|x| x.key).collect::<Vec<_>>(),
            vec!["outbox", "ledger"]
        );
        assert_eq!(s[0].failed, 1);
        assert_eq!(s[1].failed, 3);
        assert!(s[0].ratio_from_prev.is_none());
        assert!((s[1].ratio_from_prev.unwrap() - 0.8).abs() < f64::EPSILON);
    }

    #[test]
    fn flat_healthy_pipeline_is_sync_pass_through() {
        let s = funnel_stages(100, 100, 0, 0);
        assert_eq!(detect_funnel_mode(&s, 0), FUNNEL_MODE_SYNC_PASS_THROUGH);
    }

    #[test]
    fn drop_or_failure_is_async_funnel() {
        let drop = funnel_stages(100, 80, 0, 0);
        assert_eq!(detect_funnel_mode(&drop, 0), FUNNEL_MODE_ASYNC_FUNNEL);
        let fail = funnel_stages(100, 100, 0, 5);
        assert_eq!(detect_funnel_mode(&fail, 5), FUNNEL_MODE_ASYNC_FUNNEL);
    }

    #[test]
    fn ratio_none_when_prev_zero() {
        let s = funnel_stages(0, 0, 0, 0);
        assert!(s[1].ratio_from_prev.is_none());
    }

    #[test]
    fn range_parses_and_rejects_unknown() {
        let m1: OpsRange = serde_json::from_str("\"1m\"").unwrap_or_default();
        assert_eq!(m1.seconds(), 60);
        assert_eq!(m1.label(), "近 1 分钟");
        let m5: OpsRange = serde_json::from_str("\"5m\"").unwrap_or_default();
        assert_eq!(m5.seconds(), 300);
        let r: OpsRange = serde_json::from_str("\"30d\"").unwrap_or_default();
        assert_eq!(r.seconds(), 2_592_000);
        assert_eq!(r.label(), "近 30 日");
        assert!(serde_json::from_str::<OpsRange>("\"2d\"").is_err());
    }

    #[test]
    fn failed_statuses_sum_failed_and_dead_letter() {
        let rows = vec![
            repo::StatusCount {
                status: "processed".into(),
                count: 10,
            },
            repo::StatusCount {
                status: "failed".into(),
                count: 2,
            },
            repo::StatusCount {
                status: "dead_letter".into(),
                count: 1,
            },
        ];
        assert_eq!(failed_statuses(&rows), 3);
    }

    #[test]
    fn billing_funnel_cache_ttl_tiers_alignment_and_dedup_sql_match_contract() {
        assert_eq!(
            billing_funnel_cache_ttl(OpsRange::M1),
            StdDuration::from_secs(5)
        );
        assert_eq!(
            billing_funnel_cache_ttl(OpsRange::M5),
            StdDuration::from_secs(5)
        );
        assert_eq!(
            billing_funnel_cache_ttl(OpsRange::M15),
            StdDuration::from_secs(10)
        );
        assert_eq!(
            billing_funnel_cache_ttl(OpsRange::M30),
            StdDuration::from_secs(10)
        );
        assert_eq!(
            billing_funnel_cache_ttl(OpsRange::H3),
            StdDuration::from_secs(30)
        );
        assert_eq!(
            billing_funnel_cache_ttl(OpsRange::H12),
            StdDuration::from_secs(30)
        );
        assert_eq!(
            billing_funnel_cache_ttl(OpsRange::D3),
            StdDuration::from_secs(120)
        );
        assert_eq!(
            billing_funnel_cache_ttl(OpsRange::D15),
            StdDuration::from_secs(120)
        );
        assert_eq!(
            billing_funnel_cache_ttl(OpsRange::H1),
            StdDuration::from_secs(10)
        );
        assert_eq!(
            billing_funnel_cache_ttl(OpsRange::H6),
            StdDuration::from_secs(30)
        );
        assert_eq!(
            billing_funnel_cache_ttl(OpsRange::H24),
            StdDuration::from_secs(30)
        );
        assert_eq!(
            billing_funnel_cache_ttl(OpsRange::D7),
            StdDuration::from_secs(120)
        );
        assert_eq!(
            billing_funnel_cache_ttl(OpsRange::D30),
            StdDuration::from_secs(120)
        );

        let end = DateTime::parse_from_rfc3339("2026-12-16T10:23:45.678Z")
            .expect("end")
            .with_timezone(&Utc);
        assert_eq!(
            aligned_funnel_start(OpsRange::M1, end).to_rfc3339(),
            "2026-12-16T10:22:00+00:00"
        );
        assert_eq!(
            aligned_funnel_start(OpsRange::M5, end).to_rfc3339(),
            "2026-12-16T10:18:00+00:00"
        );
        assert_eq!(
            aligned_funnel_start(OpsRange::D7, end).to_rfc3339(),
            "2026-12-09T10:00:00+00:00"
        );

        assert!(repo::UNRECORDED_INFLIGHT_OUTBOX_SQL.contains("FROM billing_event_dedup r"));
        assert!(!repo::UNRECORDED_INFLIGHT_OUTBOX_SQL.contains("usage_records"));
        assert!(repo::UNRECORDED_INFLIGHT_OUTBOX_SQL.contains("INTERVAL '72 hours'"));
        assert!(repo::UNRECORDED_INFLIGHT_OUTBOX_SQL.contains("r.event_id = o.event_id"));
    }

    #[test]
    fn failure_queue_kind_parses_snake_case() {
        assert_eq!(
            serde_json::from_str::<FailureQueueKind>("\"failures\"").ok(),
            Some(FailureQueueKind::Failures)
        );
        assert_eq!(
            serde_json::from_str::<FailureQueueKind>("\"dead_letters\"").ok(),
            Some(FailureQueueKind::DeadLetters)
        );
        assert!(serde_json::from_str::<FailureQueueKind>("\"unknown\"").is_err());
    }
}
