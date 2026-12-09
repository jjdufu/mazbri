use chrono::{DateTime, Utc};
use uuid::Uuid;

pub const USAGE_HOURLY_ROLLUP_WATERMARK: &str = "usage_hourly_rollup";
pub const PIPELINE_MINUTE_STATS_WATERMARK: &str = "pipeline_minute_stats";

/// Truncate a UTC timestamp down to its enclosing UTC hour boundary (`HH:00:00Z`).
#[must_use]
pub fn floor_utc_hour(dt: DateTime<Utc>) -> DateTime<Utc> {
    let floored = dt.timestamp().div_euclid(3600) * 3600;
    DateTime::from_timestamp(floored, 0).unwrap_or(dt)
}

/// Round a UTC timestamp up to the smallest UTC hour boundary `>= dt`.
#[must_use]
pub fn ceil_utc_hour(dt: DateTime<Utc>) -> DateTime<Utc> {
    let floor = floor_utc_hour(dt);
    if floor == dt {
        floor
    } else {
        floor + chrono::Duration::hours(1)
    }
}

/// Truncate a UTC timestamp down to its enclosing UTC minute boundary (`HH:MM:00Z`).
#[must_use]
pub fn floor_utc_minute(dt: DateTime<Utc>) -> DateTime<Utc> {
    let floored = dt.timestamp().div_euclid(60) * 60;
    DateTime::from_timestamp(floored, 0).unwrap_or(dt)
}

/// Round a UTC timestamp up to the smallest UTC minute boundary `>= dt`.
#[must_use]
pub fn ceil_utc_minute(dt: DateTime<Utc>) -> DateTime<Utc> {
    let floor = floor_utc_minute(dt);
    if floor == dt {
        floor
    } else {
        floor + chrono::Duration::minutes(1)
    }
}

/// Deterministic 16-way shard index (`0..=15`) for `billing_pipeline_minute_stats`.
#[must_use]
pub fn minute_stats_shard(tenant_id: Uuid) -> i16 {
    i16::try_from(tenant_id.as_u128() & 0x0f).unwrap_or(0)
}

/// Half-open `[t_start, t_end)` decomposition into an exact hourly rollup window plus
/// optional leading/trailing sub-hour (or pre-watermark) residual windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HourlyWindowSplit {
    pub rollup_range: Option<(DateTime<Utc>, DateTime<Utc>)>,
    pub head_residual: Option<(DateTime<Utc>, DateTime<Utc>)>,
    pub tail_residual: Option<(DateTime<Utc>, DateTime<Utc>)>,
}

impl HourlyWindowSplit {
    pub fn residuals(&self) -> impl Iterator<Item = (DateTime<Utc>, DateTime<Utc>)> {
        self.head_residual.into_iter().chain(self.tail_residual)
    }
}

/// Split `[t_start, t_end)` against `usage_hourly_rollup`'s `watermark_ts`.
///
/// Full-hour queries (including all Asia/Shanghai `00:00+08 == 16:00Z` calendar-day windows)
/// covered by the watermark yield `head_residual = None` and `tail_residual = None`.
#[must_use]
pub fn split_hourly_window(
    t_start: DateTime<Utc>,
    t_end: DateTime<Utc>,
    watermark_ts: Option<DateTime<Utc>>,
) -> HourlyWindowSplit {
    if t_start >= t_end {
        return HourlyWindowSplit {
            rollup_range: None,
            head_residual: None,
            tail_residual: None,
        };
    }
    let Some(wm) = watermark_ts else {
        return HourlyWindowSplit {
            rollup_range: None,
            head_residual: Some((t_start, t_end)),
            tail_residual: None,
        };
    };
    if t_end <= wm {
        return HourlyWindowSplit {
            rollup_range: None,
            head_residual: Some((t_start, t_end)),
            tail_residual: None,
        };
    }
    let cov_start = t_start.max(wm);
    let h_start = ceil_utc_hour(cov_start);
    let h_end = floor_utc_hour(t_end);
    if h_start < h_end {
        HourlyWindowSplit {
            rollup_range: Some((h_start, h_end)),
            head_residual: (t_start < h_start).then_some((t_start, h_start)),
            tail_residual: (h_end < t_end).then_some((h_end, t_end)),
        }
    } else {
        HourlyWindowSplit {
            rollup_range: None,
            head_residual: Some((t_start, t_end)),
            tail_residual: None,
        }
    }
}

/// Read a named rollup watermark timestamp from `billing_rollup_watermarks`.
///
/// Returns `Ok(None)` when the watermark row is absent (callers fall back to raw tables).
///
/// # Errors
///
/// Propagates underlying PostgreSQL query errors.
pub async fn load_rollup_watermark<'e, E>(
    executor: E,
    name: &str,
) -> Result<Option<DateTime<Utc>>, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query_scalar("SELECT watermark_ts FROM billing_rollup_watermarks WHERE name = $1")
        .bind(name)
        .fetch_optional(executor)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dt(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).expect("rfc3339").to_utc()
    }

    #[test]
    fn hour_and_minute_rounding_handles_exact_and_fractional_timestamps() {
        let exact = dt("2026-12-09T16:00:00Z");
        assert_eq!(floor_utc_hour(exact), exact);
        assert_eq!(ceil_utc_hour(exact), exact);
        assert_eq!(floor_utc_minute(exact), exact);
        assert_eq!(ceil_utc_minute(exact), exact);

        let sub = dt("2026-12-09T16:00:00.001Z");
        assert_eq!(floor_utc_hour(sub), exact);
        assert_eq!(ceil_utc_hour(sub), dt("2026-12-09T17:00:00Z"));
        assert_eq!(floor_utc_minute(sub), exact);
        assert_eq!(ceil_utc_minute(sub), dt("2026-12-09T16:01:00Z"));
    }

    #[test]
    fn split_hourly_window_handles_exact_day_residuals_and_watermark() {
        let wm = Some(dt("1970-01-01T00:00:00Z"));
        let day_start = dt("2026-12-08T16:00:00Z");
        let day_end = dt("2026-12-09T16:00:00Z");

        // Exact Shanghai day -> 100% rollup, zero residuals
        let full = split_hourly_window(day_start, day_end, wm);
        assert_eq!(full.rollup_range, Some((day_start, day_end)));
        assert_eq!(full.head_residual, None);
        assert_eq!(full.tail_residual, None);

        // No watermark -> raw fallback
        let no_wm = split_hourly_window(day_start, day_end, None);
        assert_eq!(no_wm.rollup_range, None);
        assert_eq!(no_wm.head_residual, Some((day_start, day_end)));
        assert_eq!(no_wm.tail_residual, None);

        // Partial boundaries -> head + rollup + tail
        let p_start = dt("2026-12-08T16:15:00Z");
        let p_end = dt("2026-12-09T16:45:00Z");
        let partial = split_hourly_window(p_start, p_end, wm);
        assert_eq!(
            partial.head_residual,
            Some((p_start, dt("2026-12-08T17:00:00Z")))
        );
        assert_eq!(
            partial.rollup_range,
            Some((dt("2026-12-08T17:00:00Z"), dt("2026-12-09T16:00:00Z")))
        );
        assert_eq!(
            partial.tail_residual,
            Some((dt("2026-12-09T16:00:00Z"), p_end))
        );

        // Watermark in the middle -> head covers pre-watermark, rollup covers post-watermark
        let mid_wm = Some(dt("2026-12-09T00:00:00Z"));
        let straddle = split_hourly_window(day_start, day_end, mid_wm);
        assert_eq!(
            straddle.head_residual,
            Some((day_start, dt("2026-12-09T00:00:00Z")))
        );
        assert_eq!(
            straddle.rollup_range,
            Some((dt("2026-12-09T00:00:00Z"), day_end))
        );
        assert_eq!(straddle.tail_residual, None);

        // Sub-hour window -> raw fallback
        let short = split_hourly_window(dt("2026-12-09T16:10:00Z"), dt("2026-12-09T16:25:00Z"), wm);
        assert_eq!(short.rollup_range, None);
        assert_eq!(
            short.head_residual,
            Some((dt("2026-12-09T16:10:00Z"), dt("2026-12-09T16:25:00Z")))
        );
    }
}
