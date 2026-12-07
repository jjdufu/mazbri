//! Unified List Query contract (v1) shared across `mazbri-mgmt` and `mazbri-analytics`.
//!
//! Internal model is always `ListFilter[]`. HTTP accepts JSON `filters` and/or
//! flat `{field}_{op}` query keys. Free-text uses `q` only.

pub mod catalog;
pub mod ch;
pub mod error;
pub mod parse;
pub mod types;
pub mod validate;

pub use catalog::{FilterFieldDef, FilterValueType, ResourceFilterCatalog};
pub use ch::{
    BoundCond, BoundValue, CALL_MONITOR_FIELDS, FieldDef, FlatNumericFilters,
    collect_flat_numeric_filters, compile_filter_condition, escape_like, filters_have_timestamp,
    find_field, q_columns, validate_call_monitor_filters, value_as_string, value_as_u64,
};
pub use error::ListQueryError;
pub use parse::{ParsedListQuery, parse_filters_json, parse_flat_filters};
pub use types::{DEFAULT_MAX_FILTERS, FilterOp, FilterValue, ListFilter, ListQuery};
pub use validate::{ValidatedFilter, validate_filters};
