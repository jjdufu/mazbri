mod billing_charges;
mod call_search;
mod health;
mod metrics;
mod olap;
mod request;
mod request_analytics;
mod slo;
mod time;
mod topology;
mod traces;
#[derive(Debug, serde::Serialize)]
pub(crate) struct HandlerError {
    pub error: String,
    pub message: String,
}
pub use billing_charges::{
    query_billing_charges_by_request_ids, query_billing_charges_product_summary,
};
pub use call_search::{request_histogram, request_stages};
pub use health::AppState;
pub use health::health_check;
pub use metrics::{
    get_metric_timeseries, get_metrics_catalog, get_metrics_overview, get_services_health,
};
pub use olap::{get_active_products, olap_query};
pub use request::{lookup_request_payload_index, query_request_logs};
pub use request_analytics::{get_upstream_billing_summary, get_upstream_hourly_billing};
pub use slo::get_slo_status;
pub use time::parse_time_string;
pub use topology::get_topology;
pub use traces::{get_trace, list_trace_services, search_traces};
