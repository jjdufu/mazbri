use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Serialize;
use sqlx::{PgPool, QueryBuilder, Row};
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct GlobalRouteVersionRow {
    pub version: i64,
    pub updated_at: DateTime<Utc>,
}

/// 读取平台全局路由版本与最后更新时间。
///
/// # Errors
///
/// 底层数据库查询失败时返回错误。
pub async fn get_global_route_version(pool: &PgPool) -> Result<GlobalRouteVersionRow, sqlx::Error> {
    sqlx::query_as::<_, GlobalRouteVersionRow>(
        "SELECT version, updated_at FROM route_sync_metadata WHERE key = 'global_route_version'",
    )
    .fetch_one(pool)
    .await
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ChannelRow {
    pub id: uuid::Uuid,
    pub supplier_id: uuid::Uuid,
    pub channel_code: String,
    pub name: String,
    pub path_prefix: String,
    pub cost_price: Decimal,
    pub qps_limit: i32,
    pub status: String,
    pub config: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ChannelWithSupplierRow {
    pub id: uuid::Uuid,
    pub supplier_id: uuid::Uuid,
    pub supplier_code: String,
    pub supplier_name: String,
    pub channel_code: String,
    pub name: String,
    pub path_prefix: String,
    pub cost_price: Decimal,
    pub qps_limit: i32,
    pub status: String,
    pub config: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ChannelBoundRouteRow {
    pub binding_id: uuid::Uuid,
    pub route_rule_id: uuid::Uuid,
    pub product_uuid: uuid::Uuid,
    pub product_code: Option<String>,
    pub product_name: Option<String>,
    pub tenant_id: Option<uuid::Uuid>,
    pub tenant_code: Option<String>,
    pub tenant_name: Option<String>,
    pub priority: i32,
    pub channel_order: i32,
    pub status: String,
    pub switch_condition: serde_json::Value,
    pub created_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct RouteRuleRow {
    pub id: uuid::Uuid,
    pub tenant_id: Option<uuid::Uuid>,
    pub product_id: uuid::Uuid,
    pub priority: i32,
    pub status: String,
    pub metadata: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct RouteChannelBindingRow {
    pub id: uuid::Uuid,
    pub route_rule_id: uuid::Uuid,
    pub channel_id: uuid::Uuid,
    pub channel_order: i32,
    pub switch_condition: serde_json::Value,
    pub weight: Option<i32>,
    pub version_tag: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
pub struct ChannelInsert<'a> {
    pub id: uuid::Uuid,
    pub supplier_id: uuid::Uuid,
    pub channel_code: &'a str,
    pub name: &'a str,
    pub path_prefix: &'a str,
    pub cost_price: Decimal,
    pub qps_limit: i32,
    pub config: &'a serde_json::Value,
}
pub struct ChannelUpdate<'a> {
    pub supplier_id: Option<uuid::Uuid>,
    pub channel_code: Option<&'a str>,
    pub name: Option<&'a str>,
    pub path_prefix: Option<&'a str>,
    pub cost_price: Option<Decimal>,
    pub qps_limit: Option<i32>,
    pub status: Option<&'a str>,
    pub config: Option<&'a serde_json::Value>,
}
pub struct RouteRuleInsert<'a> {
    pub tenant_id: Option<uuid::Uuid>,
    pub product_id: uuid::Uuid,
    pub priority: i32,
    pub status: &'a str,
    pub metadata: &'a serde_json::Value,
}
pub struct RouteRuleUpdate<'a> {
    pub tenant_id: Option<uuid::Uuid>,
    pub product_id: Option<uuid::Uuid>,
    pub priority: Option<i32>,
    pub status: Option<&'a str>,
    pub metadata: Option<&'a serde_json::Value>,
}
pub struct RouteBindingInsert<'a> {
    pub route_rule_id: uuid::Uuid,
    pub channel_id: uuid::Uuid,
    pub channel_order: i32,
    pub switch_condition: &'a serde_json::Value,
    pub weight: Option<i32>,
    pub version_tag: Option<&'a str>,
}
pub struct RouteBindingUpdate<'a> {
    pub channel_id: Option<uuid::Uuid>,
    pub channel_order: Option<i32>,
    pub switch_condition: Option<&'a serde_json::Value>,
    pub weight: Option<Option<i32>>,
    pub version_tag: Option<Option<&'a str>>,
}
macro_rules! channel_columns {
    () => {
        "id, supplier_id, channel_code, name, path_prefix, cost_price, qps_limit, status, config, created_at, updated_at"
    };
}
macro_rules! route_rule_columns {
    () => {
        "id, tenant_id, product_id, priority, status, metadata, created_at, updated_at"
    };
}
macro_rules! route_binding_columns {
    () => {
        "id, route_rule_id, channel_id, channel_order, switch_condition, weight, version_tag, created_at, updated_at"
    };
}
const CHANNEL_COLUMNS: &str = channel_columns!();
const ROUTE_RULE_COLUMNS: &str = route_rule_columns!();
const ROUTE_BINDING_COLUMNS: &str = route_binding_columns!();
pub const INSERT_ROUTE_RULE_SQL: &str = concat!(
    "INSERT INTO route_rules (tenant_id, product_id, priority, status, metadata) \
     VALUES ($1, $2, $3, $4, $5) \
     RETURNING ",
    route_rule_columns!()
);
pub const INSERT_ROUTE_BINDING_SQL: &str = concat!(
    "INSERT INTO route_channel_bindings (route_rule_id, channel_id, channel_order, switch_condition, weight, version_tag) \
     VALUES ($1, $2, $3, $4, $5, $6) \
     RETURNING ",
    route_binding_columns!()
);
pub const LOCK_ROUTE_RULE_SQL: &str = concat!(
    "SELECT ",
    route_rule_columns!(),
    " FROM route_rules WHERE id = $1 FOR UPDATE"
);
pub const LOCK_ROUTE_BINDINGS_SQL: &str = concat!(
    "SELECT ",
    route_binding_columns!(),
    " FROM route_channel_bindings WHERE route_rule_id = $1 ORDER BY channel_order ASC FOR UPDATE"
);
pub const UPDATE_EMERGENCY_ROUTE_RULE_SQL: &str = concat!(
    "UPDATE route_rules \
     SET status = 'active', metadata = $2, updated_at = NOW() \
     WHERE id = $1 \
     RETURNING ",
    route_rule_columns!()
);
pub const SELECT_ROUTE_BINDINGS_BY_RULE_SQL: &str = concat!(
    "SELECT ",
    route_binding_columns!(),
    " FROM route_channel_bindings WHERE route_rule_id = $1 ORDER BY channel_order ASC"
);
fn push_channel_scope(
    builder: &mut QueryBuilder<sqlx::Postgres>,
    status: Option<&str>,
    search_pattern: Option<&str>,
    filters: &[crate::list_query::ValidatedFilter],
) -> Result<(), crate::list_query::ListQueryError> {
    if let Some(status) = status {
        builder.push(" AND c.status = ");
        builder.push_bind(status.to_string());
    }
    if let Some(pattern) = search_pattern {
        let pat = pattern.to_string();
        builder.push(" AND (c.name ILIKE ");
        builder.push_bind(pat.clone());
        builder.push(" ESCAPE '\\' OR c.channel_code ILIKE ");
        builder.push_bind(pat.clone());
        builder.push(" ESCAPE '\\' OR c.path_prefix ILIKE ");
        builder.push_bind(pat.clone());
        builder.push(" ESCAPE '\\' OR s.name ILIKE ");
        builder.push_bind(pat.clone());
        builder.push(" ESCAPE '\\' OR s.supplier_code ILIKE ");
        builder.push_bind(pat);
        builder.push(" ESCAPE '\\')");
    }
    crate::list_query::apply_pg_filters(builder, filters)
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_channels(
    pool: &PgPool,
    status: Option<&str>,
    search_pattern: Option<&str>,
    filters: &[crate::list_query::ValidatedFilter],
    page_size: i64,
    offset: i64,
) -> Result<Vec<ChannelWithSupplierRow>, sqlx::Error> {
    let mut builder: QueryBuilder<_> = QueryBuilder::new(
        "SELECT c.id, c.supplier_id, s.supplier_code, s.name AS supplier_name, c.channel_code, c.name, c.path_prefix, c.cost_price, c.qps_limit, c.status, c.config, c.created_at, c.updated_at FROM channels c JOIN suppliers s ON s.id = c.supplier_id WHERE 1=1",
    );
    push_channel_scope(&mut builder, status, search_pattern, filters)
        .map_err(|e| sqlx::Error::Protocol(e.message))?;
    builder.push(" ORDER BY c.created_at DESC LIMIT ");
    builder.push_bind(page_size);
    builder.push(" OFFSET ");
    builder.push_bind(offset);
    builder.build_query_as().fetch_all(pool).await
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn count_channels(
    pool: &PgPool,
    status: Option<&str>,
    search_pattern: Option<&str>,
    filters: &[crate::list_query::ValidatedFilter],
) -> Result<i64, sqlx::Error> {
    let mut builder: QueryBuilder<_> = QueryBuilder::new(
        "SELECT COUNT(*) FROM channels c JOIN suppliers s ON s.id = c.supplier_id WHERE 1=1",
    );
    push_channel_scope(&mut builder, status, search_pattern, filters)
        .map_err(|e| sqlx::Error::Protocol(e.message))?;
    Ok(builder.build().fetch_one(pool).await?.get(0))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn find_channel_with_supplier_by_id(
    pool: &PgPool,
    id: uuid::Uuid,
) -> Result<Option<ChannelWithSupplierRow>, sqlx::Error> {
    sqlx::query_as::<
        _,
        ChannelWithSupplierRow,
    >(
            "SELECT c.id, c.supplier_id, s.supplier_code, s.name AS supplier_name, c.channel_code, c.name, c.path_prefix, c.cost_price, c.qps_limit, c.status, c.config, c.created_at, c.updated_at
         FROM channels c
         JOIN suppliers s ON s.id = c.supplier_id
         WHERE c.id = $1",
        )
        .bind(id)
        .fetch_optional(pool)
        .await
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn find_channel_by_id(
    pool: &PgPool,
    id: uuid::Uuid,
) -> Result<Option<ChannelRow>, sqlx::Error> {
    sqlx::query_as::<_, ChannelRow>(concat!(
        "SELECT ",
        channel_columns!(),
        " FROM channels WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn insert_channel(
    pool: &PgPool,
    input: ChannelInsert<'_>,
) -> Result<ChannelRow, sqlx::Error> {
    sqlx::query_as::<_, ChannelRow>(concat!(
        "INSERT INTO channels (id, supplier_id, channel_code, name, path_prefix, cost_price, qps_limit, config) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
         RETURNING ",
        channel_columns!()
    ))
        .bind(input.id)
        .bind(input.supplier_id)
        .bind(input.channel_code)
        .bind(input.name)
        .bind(input.path_prefix)
        .bind(input.cost_price)
        .bind(input.qps_limit)
        .bind(input.config)
        .fetch_one(pool)
        .await
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_channel(
    pool: &PgPool,
    id: uuid::Uuid,
    input: ChannelUpdate<'_>,
) -> Result<Option<ChannelRow>, sqlx::Error> {
    let mut builder: QueryBuilder<_> = QueryBuilder::new("UPDATE channels SET updated_at = NOW()");
    if let Some(value) = input.supplier_id {
        builder.push(", supplier_id = ");
        builder.push_bind(value);
    }
    if let Some(value) = input.channel_code {
        builder.push(", channel_code = ");
        builder.push_bind(value);
    }
    if let Some(value) = input.name {
        builder.push(", name = ");
        builder.push_bind(value);
    }
    if let Some(value) = input.path_prefix {
        builder.push(", path_prefix = ");
        builder.push_bind(value);
    }
    if let Some(value) = input.cost_price {
        builder.push(", cost_price = ");
        builder.push_bind(value);
    }
    if let Some(value) = input.qps_limit {
        builder.push(", qps_limit = ");
        builder.push_bind(value);
    }
    if let Some(value) = input.status {
        builder.push(", status = ");
        builder.push_bind(value);
    }
    if let Some(value) = input.config {
        builder.push(", config = ");
        builder.push_bind(value);
    }
    builder.push(" WHERE id = ");
    builder.push_bind(id);
    builder.push(" RETURNING ");
    builder.push(CHANNEL_COLUMNS);
    builder.build_query_as().fetch_optional(pool).await
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn delete_channel(pool: &PgPool, id: uuid::Uuid) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query("DELETE FROM channels WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?
        .rows_affected())
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn count_route_bindings_for_channel(
    pool: &PgPool,
    id: uuid::Uuid,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM route_channel_bindings WHERE channel_id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_routes_for_channel(
    pool: &PgPool,
    channel_id: uuid::Uuid,
) -> Result<Vec<ChannelBoundRouteRow>, sqlx::Error> {
    sqlx::query_as::<_, ChannelBoundRouteRow>(
        "SELECT rcb.id AS binding_id,
                rr.id AS route_rule_id,
                rr.product_id AS product_uuid,
                p.product_id AS product_code,
                p.name AS product_name,
                rr.tenant_id,
                t.tenant_code,
                t.name AS tenant_name,
                rr.priority,
                rcb.channel_order,
                rr.status,
                rcb.switch_condition,
                rcb.created_at
           FROM route_channel_bindings rcb
           JOIN route_rules rr ON rr.id = rcb.route_rule_id
           LEFT JOIN products p ON p.id = rr.product_id
           LEFT JOIN tenants t ON t.id = rr.tenant_id
          WHERE rcb.channel_id = $1
          ORDER BY rr.priority ASC, rcb.channel_order ASC, rcb.created_at DESC",
    )
    .bind(channel_id)
    .fetch_all(pool)
    .await
}
fn push_route_rule_scope(
    builder: &mut QueryBuilder<sqlx::Postgres>,
    tenant_id: Option<uuid::Uuid>,
    product_id: Option<uuid::Uuid>,
    search: Option<&str>,
    status: Option<&str>,
    filters: &[crate::list_query::ValidatedFilter],
) -> Result<(), crate::list_query::ListQueryError> {
    if let Some(value) = tenant_id {
        builder.push(" AND tenant_id = ");
        builder.push_bind(value);
    }
    if let Some(value) = product_id {
        builder.push(" AND product_id = ");
        builder.push_bind(value);
    }
    if let Some(value) = search.map(str::trim).filter(|value| !value.is_empty()) {
        let pattern = mazbri_core::config::contains_ilike_pattern(value);
        builder.push(" AND (metadata #>> '{route_config,product_name}' ILIKE ");
        builder.push_bind(pattern.clone());
        builder.push(" ESCAPE '\\' OR metadata #>> '{route_config,product_code}' ILIKE ");
        builder.push_bind(pattern.clone());
        builder.push(" ESCAPE '\\' OR metadata #>> '{route_config,tenant_name}' ILIKE ");
        builder.push_bind(pattern.clone());
        builder.push(" ESCAPE '\\' OR metadata #>> '{route_config,tenant_code}' ILIKE ");
        builder.push_bind(pattern.clone());
        builder.push(" ESCAPE '\\' OR product_id::text ILIKE ");
        builder.push_bind(pattern.clone());
        builder.push(" ESCAPE '\\' OR tenant_id::text ILIKE ");
        builder.push_bind(pattern);
        builder.push(" ESCAPE '\\')");
    }
    if let Some(value) = status {
        builder.push(" AND status = ");
        builder.push_bind(value.to_string());
    }
    crate::list_query::apply_pg_filters(builder, filters)
}

/// `list_route_rules` 的查询条件。
pub struct ListRouteRulesQuery<'a> {
    pub tenant_id: Option<uuid::Uuid>,
    pub product_id: Option<uuid::Uuid>,
    pub search: Option<&'a str>,
    pub status: Option<&'a str>,
    pub filters: &'a [crate::list_query::ValidatedFilter],
    pub page_size: i64,
    pub offset: i64,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_route_rules(
    pool: &PgPool,
    params: ListRouteRulesQuery<'_>,
) -> Result<Vec<RouteRuleRow>, sqlx::Error> {
    let ListRouteRulesQuery {
        tenant_id,
        product_id,
        search,
        status,
        filters,
        page_size,
        offset,
    } = params;
    let mut builder: QueryBuilder<_> = QueryBuilder::new(concat!(
        "SELECT ",
        route_rule_columns!(),
        " FROM route_rules WHERE 1=1"
    ));
    push_route_rule_scope(&mut builder, tenant_id, product_id, search, status, filters)
        .map_err(|e| sqlx::Error::Protocol(e.message))?;
    builder.push(" ORDER BY priority ASC, created_at DESC LIMIT ");
    builder.push_bind(page_size);
    builder.push(" OFFSET ");
    builder.push_bind(offset);
    builder.build_query_as().fetch_all(pool).await
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn count_route_rules(
    pool: &PgPool,
    tenant_id: Option<uuid::Uuid>,
    product_id: Option<uuid::Uuid>,
    search: Option<&str>,
    status: Option<&str>,
    filters: &[crate::list_query::ValidatedFilter],
) -> Result<i64, sqlx::Error> {
    let mut builder: QueryBuilder<_> =
        QueryBuilder::new("SELECT COUNT(*) FROM route_rules WHERE 1=1");
    push_route_rule_scope(&mut builder, tenant_id, product_id, search, status, filters)
        .map_err(|e| sqlx::Error::Protocol(e.message))?;
    Ok(builder.build().fetch_one(pool).await?.get(0))
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn find_route_rule_by_id(
    pool: &PgPool,
    id: uuid::Uuid,
) -> Result<Option<RouteRuleRow>, sqlx::Error> {
    sqlx::query_as::<_, RouteRuleRow>(concat!(
        "SELECT ",
        route_rule_columns!(),
        " FROM route_rules WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn insert_route_rule(
    pool: &PgPool,
    input: RouteRuleInsert<'_>,
) -> Result<RouteRuleRow, sqlx::Error> {
    sqlx::query_as::<_, RouteRuleRow>(INSERT_ROUTE_RULE_SQL)
        .bind(input.tenant_id)
        .bind(input.product_id)
        .bind(input.priority)
        .bind(input.status)
        .bind(input.metadata)
        .fetch_one(pool)
        .await
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_route_rule(
    pool: &PgPool,
    id: uuid::Uuid,
    input: RouteRuleUpdate<'_>,
) -> Result<Option<RouteRuleRow>, sqlx::Error> {
    let mut builder: QueryBuilder<_> =
        QueryBuilder::new("UPDATE route_rules SET updated_at = NOW()");
    if let Some(value) = input.tenant_id {
        builder.push(", tenant_id = ");
        builder.push_bind(value);
    }
    if let Some(value) = input.product_id {
        builder.push(", product_id = ");
        builder.push_bind(value);
    }
    if let Some(value) = input.priority {
        builder.push(", priority = ");
        builder.push_bind(value);
    }
    if let Some(value) = input.status {
        builder.push(", status = ");
        builder.push_bind(value);
    }
    if let Some(value) = input.metadata {
        builder.push(", metadata = ");
        builder.push_bind(value);
    }
    builder.push(" WHERE id = ");
    builder.push_bind(id);
    builder.push(" RETURNING ");
    builder.push(ROUTE_RULE_COLUMNS);
    builder.build_query_as().fetch_optional(pool).await
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn delete_route_rule(pool: &PgPool, id: uuid::Uuid) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query("DELETE FROM route_rules WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?
        .rows_affected())
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn list_route_bindings(
    pool: &PgPool,
    route_rule_id: uuid::Uuid,
) -> Result<Vec<RouteChannelBindingRow>, sqlx::Error> {
    sqlx::query_as::<_, RouteChannelBindingRow>(SELECT_ROUTE_BINDINGS_BY_RULE_SQL)
        .bind(route_rule_id)
        .fetch_all(pool)
        .await
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn find_route_binding_by_id(
    pool: &PgPool,
    id: uuid::Uuid,
) -> Result<Option<RouteChannelBindingRow>, sqlx::Error> {
    sqlx::query_as::<_, RouteChannelBindingRow>(concat!(
        "SELECT ",
        route_binding_columns!(),
        " FROM route_channel_bindings WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn insert_route_binding(
    pool: &PgPool,
    input: RouteBindingInsert<'_>,
) -> Result<RouteChannelBindingRow, sqlx::Error> {
    sqlx::query_as::<_, RouteChannelBindingRow>(INSERT_ROUTE_BINDING_SQL)
        .bind(input.route_rule_id)
        .bind(input.channel_id)
        .bind(input.channel_order)
        .bind(input.switch_condition)
        .bind(input.weight)
        .bind(input.version_tag)
        .fetch_one(pool)
        .await
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn update_route_binding(
    pool: &PgPool,
    id: uuid::Uuid,
    input: RouteBindingUpdate<'_>,
) -> Result<Option<RouteChannelBindingRow>, sqlx::Error> {
    let mut builder: QueryBuilder<_> =
        QueryBuilder::new("UPDATE route_channel_bindings SET updated_at = NOW()");
    if let Some(value) = input.channel_id {
        builder.push(", channel_id = ");
        builder.push_bind(value);
    }
    if let Some(value) = input.channel_order {
        builder.push(", channel_order = ");
        builder.push_bind(value);
    }
    if let Some(value) = input.switch_condition {
        builder.push(", switch_condition = ");
        builder.push_bind(value);
    }
    if let Some(value) = input.weight {
        builder.push(", weight = ");
        builder.push_bind(value);
    }
    if let Some(value) = input.version_tag {
        builder.push(", version_tag = ");
        builder.push_bind(value);
    }
    builder.push(" WHERE id = ");
    builder.push_bind(id);
    builder.push(" RETURNING ");
    builder.push(ROUTE_BINDING_COLUMNS);
    builder.build_query_as().fetch_optional(pool).await
}
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn delete_route_binding(pool: &PgPool, id: uuid::Uuid) -> Result<u64, sqlx::Error> {
    Ok(
        sqlx::query("DELETE FROM route_channel_bindings WHERE id = $1")
            .bind(id)
            .execute(pool)
            .await?
            .rows_affected(),
    )
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn get_max_channel_code_matching_pattern(
    pool: &PgPool,
) -> Result<Option<String>, sqlx::Error> {
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT channel_code FROM channels WHERE channel_code ~ '^8[0-9]{8}$' ORDER BY channel_code DESC LIMIT 1"
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(code,)| code))
}
