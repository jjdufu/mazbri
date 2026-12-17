pub use crate::models::RequestLogEntry;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub struct RequestLogQueryParams {
    pub start_time: Option<DateTime<Utc>>,
    pub end_time: Option<DateTime<Utc>>,
    /// Free-text keyword (`q`).
    pub q: Option<String>,
    pub request_id: Option<String>,
    pub trace_id: Option<String>,
    pub tenant_id: Option<String>,
    pub tenant_code: Option<String>,
    pub product_id: Option<String>,
    pub supplier_id: Option<String>,
    pub supplier_code: Option<String>,
    pub channel_id: Option<String>,
    pub channel_code: Option<String>,
    pub path: Option<String>,
    pub route_template: Option<String>,
    pub client_ip: Option<String>,
    pub upstream_host: Option<String>,
    pub upstream_status_code: Option<u16>,
    pub error_code: Option<String>,
    pub error_stage: Option<String>,
    pub response_flags: Option<String>,
    pub status_code: Option<u16>,
    /// Access-log writer scope (`request_logs.event_target`).
    pub event_target: Option<EventTarget>,
    /// Structured filters (already validated against `call_monitor` catalog).
    pub filters: Vec<mazbri_core::list_query::ListFilter>,
    /// When set, list/search only inside the latest N rows (event-target scoped), then apply filters.
    pub latest_universe_limit: Option<usize>,
    /// When true, restrict rows to business failures (`call_semantics::SQL_IS_FAILURE`).
    pub errors_only: bool,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone)]
pub struct RequestLogQueryResult {
    pub logs: Vec<RequestLogEntry>,
    pub total: u64,
}

/// `request_logs.event_target`: which writer produced the access-log row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventTarget {
    Gateway,
    Bypass,
    Billing,
}

impl EventTarget {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gateway => "gateway",
            Self::Bypass => "bypass",
            Self::Billing => "billing",
        }
    }
}
