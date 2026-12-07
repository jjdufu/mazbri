//! Unified List Query contract (v1).
//! Docs: `wfdh/前端列表搜索与结构化筛选-改造方案.md`
//!
//! Internal model is always `ListFilter[]`. HTTP accepts JSON `filters` and/or
//! flat `{field}_{op}` query keys. Free-text uses `q` only.
//! PostgreSQL lists: parse/validate then [`apply_pg_filters`] on a shared WHERE builder.

mod catalog;
mod pg;

pub use catalog::{
    admins_catalog, audit_logs_catalog, authorizations_catalog, bills_catalog,
    call_monitor_catalog, callback_deliveries_catalog, callback_subscriptions_catalog,
    certificates_catalog, channels_catalog, config_center_catalog, products_catalog,
    reconciliation_catalog, routes_catalog, suppliers_catalog, tenants_catalog,
};
pub use mazbri_core::list_query::{
    DEFAULT_MAX_FILTERS, FilterFieldDef, FilterOp, FilterValue, FilterValueType, ListFilter,
    ListQuery, ListQueryError, ParsedListQuery, ResourceFilterCatalog, ValidatedFilter,
    parse_filters_json, parse_flat_filters, validate_filters,
};
pub use pg::{apply_pg_filters, parse_and_validate_filters, parse_datetime_literal};
