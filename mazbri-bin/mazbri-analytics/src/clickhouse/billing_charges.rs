use super::ClickHouseClient;
use crate::error::{AnalyticsError, Result};
use clickhouse::Row;
use mazbri_core::list_query::BoundValue;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt::Write as _;
use uuid::Uuid;

const MAX_REQUEST_IDS: usize = 200;
const MAX_REQUEST_ID_LEN: usize = 128;
const MAX_WINDOW_SECS: i64 = 31 * 86_400;
const RETENTION_CLOCK_SKEW_SECS: i64 = 60;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillingChargesByRequestIdsRequest {
    pub request_ids: Vec<String>,
    pub start: i64,
    pub end: i64,
    #[serde(default)]
    pub tenant_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BillingChargeRecord {
    pub event_id: String,
    pub request_id: String,
    pub tenant_id: String,
    pub product_id: String,
    pub billable_units: i64,
    pub billable_amount: String,
    pub recorded_at_ms: i64,
    pub charged_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BillingChargeFallbackRequest {
    pub request_id: String,
    pub event_id: String,
    pub tenant_id: String,
    pub product_id: String,
    pub price: String,
    pub billable: u8,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BillingChargesByRequestIdsResponse {
    pub charges: Vec<BillingChargeRecord>,
    pub fallback_requests: Vec<BillingChargeFallbackRequest>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillingChargesProductSummaryRequest {
    pub start: i64,
    pub end: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BillingChargeProductSummaryRow {
    pub product_id: String,
    pub billable_call_count: i64,
    pub billable_amount: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BillingChargesProductSummaryResponse {
    pub rows: Vec<BillingChargeProductSummaryRow>,
}

#[derive(Debug, Row, Deserialize)]
struct ChBillingChargeRow {
    event_id: String,
    request_id: String,
    tenant_id_str: String,
    product_id: String,
    billable_units: i64,
    billable_amount_str: String,
    recorded_at_ms: i64,
    charged_at_ms: i64,
}

#[derive(Debug, Row, Deserialize)]
struct ChFallbackRequestRow {
    request_id: String,
    resolved_event_id: String,
    resolved_tenant_id: String,
    resolved_product_id: String,
    resolved_price: String,
    resolved_billable: u8,
}

#[derive(Debug, Row, Deserialize)]
struct ChProductSummaryRow {
    product_id: String,
    billable_call_count: i64,
    total_billable_amount: String,
}

fn invalid(msg: impl Into<String>) -> AnalyticsError {
    AnalyticsError::Config(msg.into())
}

impl BillingChargesByRequestIdsRequest {
    /// Validate `request_ids`, `[start, end)` window and optional `tenant_ids`.
    ///
    /// # Errors
    ///
    /// Returns `AnalyticsError::Config` when inputs are malformed or exceed limits.
    pub fn validate(&self) -> Result<(Vec<String>, Option<Vec<String>>)> {
        if self.end <= self.start {
            return Err(invalid("end 必须大于 start"));
        }
        if self.end.saturating_sub(self.start) > MAX_WINDOW_SECS {
            return Err(invalid(format!(
                "查询时间窗跨度不能超过 {MAX_WINDOW_SECS} 秒"
            )));
        }
        if self.request_ids.is_empty() {
            return Err(invalid("request_ids 不能为空"));
        }
        let mut req_ids = Vec::with_capacity(self.request_ids.len());
        let mut seen = HashSet::with_capacity(self.request_ids.len());
        for raw in &self.request_ids {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.len() > MAX_REQUEST_ID_LEN {
                return Err(invalid(format!(
                    "request_id 长度不能超过 {MAX_REQUEST_ID_LEN}"
                )));
            }
            if seen.insert(trimmed.to_string()) {
                req_ids.push(trimmed.to_string());
            }
            if req_ids.len() > MAX_REQUEST_IDS {
                return Err(invalid(format!("request_ids 最多 {MAX_REQUEST_IDS} 个")));
            }
        }
        if req_ids.is_empty() {
            return Err(invalid("request_ids 不能为空"));
        }

        let tenants = if let Some(ref raw_tenants) = self.tenant_ids {
            let mut out = Vec::with_capacity(raw_tenants.len());
            let mut seen_t = HashSet::with_capacity(raw_tenants.len());
            for raw in raw_tenants {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let parsed = Uuid::parse_str(trimmed)
                    .map_err(|_| invalid(format!("tenant_id 格式无效: {trimmed}")))?;
                let normalized = parsed.to_string();
                if seen_t.insert(normalized.clone()) {
                    out.push(normalized);
                }
                if out.len() > MAX_REQUEST_IDS {
                    return Err(invalid(format!("tenant_ids 最多 {MAX_REQUEST_IDS} 个")));
                }
            }
            Some(out)
        } else {
            None
        };

        Ok((req_ids, tenants))
    }
}

impl BillingChargesProductSummaryRequest {
    /// Validate `[start, end)` against `billing_charges_ttl_days` retention lower bound.
    ///
    /// # Errors
    ///
    /// Returns `AnalyticsError::Config` when window is invalid or precedes TTL lower bound.
    pub fn validate_at(&self, now_unix: i64, ttl_days: u32) -> Result<()> {
        if self.end <= self.start {
            return Err(invalid("end 必须大于 start"));
        }
        if self.end.saturating_sub(self.start) > MAX_WINDOW_SECS {
            return Err(invalid(format!(
                "查询时间窗跨度不能超过 {MAX_WINDOW_SECS} 秒"
            )));
        }
        let days = ttl_days.max(1);
        let min_start =
            now_unix.saturating_sub(i64::from(days) * 86_400 + RETENTION_CLOCK_SKEW_SECS);
        if self.start < min_start {
            return Err(invalid(format!(
                "billing_charges 仅保留近 {days} 天，查询起点早于保留下界"
            )));
        }
        Ok(())
    }
}

fn placeholders(count: usize, wrap_uuid: bool) -> String {
    (0..count)
        .map(|_| if wrap_uuid { "toUUID(?)" } else { "?" })
        .collect::<Vec<_>>()
        .join(", ")
}

impl ClickHouseClient {
    /// Query settled `billing_charges FINAL` by `request_ids` within `[start, end)` and optional
    /// `tenant_ids`; for any unfound `request_ids`, look up `request_logs FINAL` to resolve
    /// `event_id` and request metadata for second-level publish gap fallback.
    ///
    /// # Errors
    ///
    /// Returns validation or `ClickHouse` execution errors.
    pub async fn query_billing_charges_by_request_ids(
        &self,
        req: &BillingChargesByRequestIdsRequest,
    ) -> Result<BillingChargesByRequestIdsResponse> {
        let (req_ids, tenants) = req.validate()?;
        if let Some(ref t) = tenants
            && t.is_empty()
        {
            return Ok(BillingChargesByRequestIdsResponse::default());
        }

        // 1. Query `billing_charges FINAL` (pruned by `recorded_at` daily partition + `idx_bc_request_id`).
        let mut sql = format!(
            "SELECT \
                event_id, \
                request_id, \
                toString(tenant_id) AS tenant_id_str, \
                product_id, \
                billable_units, \
                toString(billable_amount) AS billable_amount_str, \
                toUnixTimestamp64Milli(recorded_at) AS recorded_at_ms, \
                toUnixTimestamp64Milli(charged_at) AS charged_at_ms \
             FROM billing_charges FINAL \
             WHERE recorded_at >= toDateTime(toInt64(?), 'UTC') \
               AND recorded_at < toDateTime(toInt64(?), 'UTC') \
               AND request_id IN ({})",
            placeholders(req_ids.len(), false)
        );
        let mut binds =
            Vec::with_capacity(2 + req_ids.len() + tenants.as_ref().map_or(0, Vec::len));
        binds.push(BoundValue::I64(req.start));
        binds.push(BoundValue::I64(req.end));
        for id in &req_ids {
            binds.push(BoundValue::Str(id.clone()));
        }
        if let Some(ref t) = tenants {
            let _ = write!(sql, " AND tenant_id IN ({})", placeholders(t.len(), true));
            for tid in t {
                binds.push(BoundValue::Str(tid.clone()));
            }
        }
        sql.push_str(" ORDER BY recorded_at ASC");

        let rows: Vec<ChBillingChargeRow> = self.execute_bound_query(&sql, &binds).await?;
        let mut found_req_ids = HashSet::with_capacity(rows.len());
        let charges: Vec<BillingChargeRecord> = rows
            .into_iter()
            .map(|r| {
                found_req_ids.insert(r.request_id.clone());
                BillingChargeRecord {
                    event_id: r.event_id,
                    request_id: r.request_id,
                    tenant_id: r.tenant_id_str,
                    product_id: r.product_id,
                    billable_units: r.billable_units,
                    billable_amount: r.billable_amount_str,
                    recorded_at_ms: r.recorded_at_ms,
                    charged_at_ms: r.charged_at_ms,
                }
            })
            .collect();

        // 2. For `request_ids` absent from `billing_charges`, resolve `event_id` from `request_logs FINAL`.
        let unfound: Vec<String> = req_ids
            .into_iter()
            .filter(|id| !found_req_ids.contains(id))
            .collect();
        let fallback_requests = if unfound.is_empty() {
            Vec::new()
        } else {
            self.query_fallback_requests_by_ids(req.start, req.end, &unfound, tenants.as_deref())
                .await?
        };

        Ok(BillingChargesByRequestIdsResponse {
            charges,
            fallback_requests,
        })
    }

    async fn query_fallback_requests_by_ids(
        &self,
        start: i64,
        end: i64,
        unfound: &[String],
        tenants: Option<&[String]>,
    ) -> Result<Vec<BillingChargeFallbackRequest>> {
        let mut fb_sql = format!(
            "SELECT \
                request_id, \
                argMax(event_id, attempt_order) AS resolved_event_id, \
                argMax(tenant_id, attempt_order) AS resolved_tenant_id, \
                argMax(product_id, attempt_order) AS resolved_product_id, \
                argMax(price, attempt_order) AS resolved_price, \
                max(billable) AS resolved_billable \
             FROM request_logs FINAL \
             WHERE service = 'mazbri-gateway' \
               AND timestamp >= toDateTime(toInt64(?), 'UTC') \
               AND timestamp < toDateTime(toInt64(?), 'UTC') \
               AND request_id IN ({}) \
               AND event_id != ''",
            placeholders(unfound.len(), false)
        );
        let mut fb_binds =
            Vec::with_capacity(2 + unfound.len() + tenants.map_or(0, <[String]>::len));
        fb_binds.push(BoundValue::I64(start));
        fb_binds.push(BoundValue::I64(end));
        for id in unfound {
            fb_binds.push(BoundValue::Str(id.clone()));
        }
        if let Some(t) = tenants {
            let _ = write!(
                fb_sql,
                " AND tenant_id IN ({})",
                placeholders(t.len(), false)
            );
            for tid in t {
                fb_binds.push(BoundValue::Str(tid.clone()));
            }
        }
        fb_sql.push_str(" GROUP BY request_id");

        let fb_rows: Vec<ChFallbackRequestRow> =
            self.execute_bound_query(&fb_sql, &fb_binds).await?;
        Ok(fb_rows
            .into_iter()
            .map(|r| BillingChargeFallbackRequest {
                request_id: r.request_id,
                event_id: r.resolved_event_id,
                tenant_id: r.resolved_tenant_id,
                product_id: r.resolved_product_id,
                price: r.resolved_price,
                billable: r.resolved_billable,
            })
            .collect())
    }

    /// Aggregate settled `billing_charges FINAL` positive amounts by `product_id` over `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns validation (including TTL exceeded) or `ClickHouse` execution errors.
    pub async fn query_billing_charges_product_summary(
        &self,
        req: &BillingChargesProductSummaryRequest,
        now_unix: i64,
    ) -> Result<BillingChargesProductSummaryResponse> {
        req.validate_at(now_unix, self.billing_charges_ttl_days)?;
        let sql = "SELECT \
                product_id, \
                toInt64(count()) AS billable_call_count, \
                toString(sum(billable_amount)) AS total_billable_amount \
             FROM billing_charges FINAL \
             WHERE recorded_at >= toDateTime(toInt64(?), 'UTC') \
               AND recorded_at < toDateTime(toInt64(?), 'UTC') \
               AND billable_amount > 0 \
             GROUP BY product_id \
             ORDER BY product_id ASC";
        let binds = [BoundValue::I64(req.start), BoundValue::I64(req.end)];
        let rows: Vec<ChProductSummaryRow> = self.execute_bound_query(sql, &binds).await?;
        Ok(BillingChargesProductSummaryResponse {
            rows: rows
                .into_iter()
                .map(|r| BillingChargeProductSummaryRow {
                    product_id: r.product_id,
                    billable_call_count: r.billable_call_count,
                    billable_amount: r.total_billable_amount,
                })
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn product_summary_rejects_window_older_than_billing_charges_ttl() {
        let now = 1_765_891_200i64;
        let ok_req = BillingChargesProductSummaryRequest {
            start: now - 6 * 86_400,
            end: now - 5 * 86_400,
        };
        assert!(ok_req.validate_at(now, 7).is_ok());

        let expired_req = BillingChargesProductSummaryRequest {
            start: now - 8 * 86_400,
            end: now - 7 * 86_400,
        };
        assert!(expired_req.validate_at(now, 7).is_err());

        let inverted = BillingChargesProductSummaryRequest {
            start: now,
            end: now,
        };
        assert!(inverted.validate_at(now, 7).is_err());
    }

    #[test]
    fn by_request_ids_validates_uuids_and_deduplicates() {
        let tid = Uuid::now_v7().to_string();
        let req = BillingChargesByRequestIdsRequest {
            request_ids: vec!["r1".into(), "r1".into(), "r2".into()],
            start: 1000,
            end: 2000,
            tenant_ids: Some(vec![tid.clone(), tid.clone()]),
        };
        let (rids, tids) = req.validate().expect("valid");
        assert_eq!(rids, vec!["r1", "r2"]);
        assert_eq!(tids, Some(vec![tid]));

        let bad_tid = BillingChargesByRequestIdsRequest {
            request_ids: vec!["r1".into()],
            start: 1000,
            end: 2000,
            tenant_ids: Some(vec!["not-a-uuid".into()]),
        };
        assert!(bad_tid.validate().is_err());
    }
}
