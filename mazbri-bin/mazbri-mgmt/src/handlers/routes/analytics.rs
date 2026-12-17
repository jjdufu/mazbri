use super::super::analytics_handlers;
use super::super::ops_anomalies_handlers;
use super::super::ops_changes_handlers;
use super::super::ops_slo_handlers;
use super::super::payload_vault;
use super::super::state::AppState;
use axum::{
    Router,
    routing::{get, post},
};

fn metrics_and_ops_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/stats/ops/inventory",
            get(analytics_handlers::get_platform_inventory),
        )
        .route(
            "/stats/metrics/overview",
            get(analytics_handlers::get_metrics_overview),
        )
        .route(
            "/stats/metrics/timeseries",
            get(analytics_handlers::get_metric_timeseries),
        )
        .route(
            "/stats/metrics/catalog",
            get(analytics_handlers::get_metrics_catalog),
        )
        .route(
            "/stats/metrics/services/health",
            get(analytics_handlers::get_services_health),
        )
        .route(
            "/stats/metrics/topology",
            get(analytics_handlers::get_metrics_topology),
        )
        .route(
            "/stats/olap/query",
            post(analytics_handlers::post_olap_query),
        )
        .route(
            "/stats/ops/changes",
            get(ops_changes_handlers::get_ops_changes),
        )
        .route(
            "/stats/ops/anomalies",
            get(ops_anomalies_handlers::list_anomalies),
        )
        .route(
            "/stats/ops/slos/status",
            get(ops_slo_handlers::list_slo_status),
        )
        .route(
            "/stats/ops/products/names",
            get(ops_anomalies_handlers::list_product_names),
        )
        .route(
            "/stats/ops/products/zero-calls",
            get(ops_anomalies_handlers::list_zero_call_products),
        )
}

fn calls_and_traces_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/stats/calls/customer",
            get(analytics_handlers::get_customer_call_logs),
        )
        .route(
            "/stats/calls/upstream",
            get(analytics_handlers::get_upstream_call_logs),
        )
        .route(
            "/stats/calls/customer/histogram",
            get(analytics_handlers::get_customer_call_histogram),
        )
        .route(
            "/stats/calls/upstream/histogram",
            get(analytics_handlers::get_upstream_call_histogram),
        )
        .route(
            "/stats/calls/payload/step-up",
            post(payload_vault::step_up_payload_vault),
        )
        .route(
            "/stats/calls/payload",
            post(payload_vault::preview_payload_vault),
        )
        .route(
            "/stats/calls/payload/export-ticket",
            post(payload_vault::create_payload_export_ticket),
        )
        .route(
            "/stats/calls/payload/export",
            post(payload_vault::export_payload_vault_zip),
        )
        .route(
            "/stats/calls/stages",
            get(analytics_handlers::get_call_stages),
        )
        .route(
            "/stats/traces/services",
            get(analytics_handlers::list_trace_services),
        )
        .route(
            "/stats/traces/search",
            get(analytics_handlers::search_traces),
        )
        .route(
            "/stats/traces/billing",
            get(analytics_handlers::get_trace_billing),
        )
        .route(
            "/stats/traces/{trace_id}",
            get(analytics_handlers::get_trace),
        )
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .merge(metrics_and_ops_routes())
        .merge(calls_and_traces_routes())
}
