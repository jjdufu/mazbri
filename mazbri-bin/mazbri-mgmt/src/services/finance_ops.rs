//! 经营看板金额 SSOT：日收入/成本增量汇总表、租户窗内消费切片与账户余额只读。
//!
//! - `revenue` / `tenant_spend`：同源自扣费事务实时累加的 `daily_revenue_cost_delta` / `daily_revenue_cost`
//! - `cost`：来自 `upstream_hourly_settlements`；`has_cost=false` 表示未接入，禁止按 0 成本算满毛利
//! - `cost_status`：`ok` | `unavailable` | `partial`；单切片 `Partial`/`Unavailable` 时 `margin*` 为 null，窗级 `partial` 仅聚合 `Ok` 已核算日并由前端附徽标提示

use crate::services::billing::BillingError;
use chrono::{DateTime, Duration, FixedOffset, NaiveDate, TimeZone, Utc};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::Serialize;
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use tracing::{error, info};
use uuid::Uuid;

const DAILY_REVENUE_COST_SYNC_LOCK_KEY: i64 = 0x4d41_5a42_5249_4452;

fn db_err(context: &'static str) -> impl FnOnce(sqlx::Error) -> BillingError {
    move |e| {
        error!(error = %e, context, "finance ops query failed");
        BillingError::Database
    }
}

pub const COST_STATUS_OK: &str = "ok";
pub const COST_STATUS_UNAVAILABLE: &str = "unavailable";
pub const COST_STATUS_PARTIAL: &str = "partial";
pub const MONEY_WINDOW_SEMANTICS: &str = "window";

const ZERO_TENANT: Uuid = Uuid::nil();

#[derive(Debug, Clone, Serialize)]
pub struct MoneyWindow {
    pub start: String,
    pub end: String,
    pub semantics: &'static str,
    pub label: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DailyFinancePoint {
    pub day: NaiveDate,
    pub revenue: String,
    pub cost: String,
    pub cost_status: &'static str,
    pub margin: Option<String>,
    pub margin_rate: Option<f64>,
    pub cbpro_revenue: String,
    pub saved_upstream_cost: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FinanceOverview {
    pub window: MoneyWindow,
    pub days: Vec<DailyFinancePoint>,
    pub revenue_total: String,
    pub cost_total: String,
    pub cost_status: &'static str,
    pub margin_total: Option<String>,
    pub margin_rate: Option<f64>,
    pub cbpro_revenue_total: String,
    pub saved_upstream_cost_total: String,
    pub inverted_days: Vec<NaiveDate>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RankRow {
    /// 稳定主键（租户 UUID / `product_id` / `supplier_code`），仅次要「复制 ID」用。
    pub key: String,
    /// 面向 UI 的名称；与 `key` 分离，禁止把裸 UUID 当唯一展示列。
    pub display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_code: Option<String>,
    pub revenue: String,
    pub cost: String,
    pub cost_status: &'static str,
    pub margin: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FinanceRanks {
    pub window: MoneyWindow,
    pub by_tenant: Vec<RankRow>,
    pub by_product: Vec<RankRow>,
    pub by_supplier: Vec<RankRow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BalanceRow {
    pub tenant_id: String,
    pub tenant_code: Option<String>,
    pub tenant_name: Option<String>,
    pub balance: String,
    pub credit_limit: String,
    pub available_balance: String,
    pub status: String,
    pub recent_recharge: String,
    pub avg_daily_spend: String,
    pub days_remaining: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TenantSpend {
    pub window: MoneyWindow,
    pub tenant_id: String,
    pub tenant_code: String,
    pub tenant_name: String,
    /// 租户视角窗内支出（与平台对该租户的 `revenue` 同切片）。
    pub tenant_spend: String,
    /// 平台视角该租户窗内应计收入（与 `tenant_spend` 同源）。
    pub revenue_platform: String,
    pub cost_total: String,
    pub cost_status: &'static str,
    pub margin_total: Option<String>,
    pub margin_rate: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReconcileCalendarDay {
    pub day: NaiveDate,
    pub open_count: i64,
    pub resolved_count: i64,
    pub error_count: i64,
    pub status: String,
}

/// 按东八区（`Asia/Shanghai`）自然日闭区间 `[start_day, end_day]`（对应半开时间窗
/// `[start 00:00:00+08:00, (end + 1d) 00:00:00+08:00)`）刷新 `daily_revenue_cost` 中的上游成本行。
///
/// 收入始终由扣费事务写 `daily_revenue_cost_delta` 并经折叠任务维护；本任务仅刷新 `has_cost = true` 的上游成本行，
/// 避免与折叠任务并发冲突双计收入。
///
/// # Errors
///
/// 数据库执行失败时返回 [`BillingError::Database`]。
pub async fn sync_daily_revenue_cost_window(
    pool: &PgPool,
    start_day: NaiveDate,
    end_day: NaiveDate,
) -> Result<(), BillingError> {
    if start_day > end_day {
        return Ok(());
    }

    let mut tx = pool
        .begin()
        .await
        .map_err(db_err("begin sync_daily_revenue_cost_window"))?;

    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(DAILY_REVENUE_COST_SYNC_LOCK_KEY)
        .execute(&mut *tx)
        .await
        .map_err(db_err("lock sync_daily_revenue_cost_window"))?;

    sync_daily_upstream_cost_only_range(&mut tx, start_day, end_day).await?;

    tx.commit()
        .await
        .map_err(db_err("commit sync_daily_revenue_cost_window"))?;
    info!(%start_day, %end_day, "synced daily_revenue_cost upstream cost window");
    Ok(())
}

async fn sync_daily_upstream_cost_only_range(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    start_day: NaiveDate,
    end_day: NaiveDate,
) -> Result<(), BillingError> {
    let start_ts = shanghai_day_start_utc(start_day);
    let end_exclusive_day = end_day.succ_opt().unwrap_or(end_day);
    let end_ts = shanghai_day_start_utc(end_exclusive_day);

    sqlx::query(
        "DELETE FROM daily_revenue_cost \
         WHERE day >= $1 AND day <= $2 AND supplier_code <> '' AND has_cost = true",
    )
    .bind(start_day)
    .bind(end_day)
    .execute(&mut **tx)
    .await
    .map_err(db_err("delete daily_revenue_cost upstream rows"))?;

    sqlx::query(
        "INSERT INTO daily_revenue_cost \
            (day, tenant_id, product_id, supplier_code, revenue, cost, has_cost, updated_at) \
         SELECT \
            (window_start AT TIME ZONE 'Asia/Shanghai')::date AS day, \
            '00000000-0000-0000-0000-000000000000'::uuid AS tenant_id, \
            ''::varchar(100) AS product_id, \
            supplier_code, \
            0::numeric(18, 6) AS revenue, \
            SUM(settlement_amount)::numeric(18, 6) AS cost, \
            true AS has_cost, \
            NOW() \
         FROM upstream_hourly_settlements \
         WHERE window_start >= $1 AND window_start < $2 \
         GROUP BY 1, 2, 3, 4 \
         ON CONFLICT (day, tenant_id, product_id, supplier_code) DO UPDATE \
         SET cost = EXCLUDED.cost, has_cost = true, updated_at = NOW()",
    )
    .bind(start_ts)
    .bind(end_ts)
    .execute(&mut **tx)
    .await
    .map_err(db_err("upsert daily_revenue_cost upstream rows"))?;
    Ok(())
}

fn dec(v: Decimal) -> String {
    v.normalize().to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CostCoverage {
    Ok,
    Partial,
    Unavailable,
}

impl CostCoverage {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => COST_STATUS_OK,
            Self::Partial => COST_STATUS_PARTIAL,
            Self::Unavailable => COST_STATUS_UNAVAILABLE,
        }
    }
}

/// 单切片（单日 / 单租户 / 单产品 / 单供应商）成本覆盖判定：
/// - `has_upstream_cost` 为真（常规上游结算日、供应商结算行或零收入亏损日），
///   或 `upstream_revenue == 0 && zero_cost_revenue > 0`（全量由 `cbpro` / `cache` 零回源承接）-> `Ok`；
/// - `!has_upstream_cost && upstream_revenue > 0 && zero_cost_revenue > 0`（同切片内混杂未结算回源与确定零成本直出）-> `Partial`；
/// - 其余无成本场景 -> `Unavailable`。
#[must_use]
pub fn classify_cost_coverage(
    revenue: Decimal,
    cbpro_revenue: Decimal,
    cache_revenue: Decimal,
    has_upstream_cost: bool,
) -> CostCoverage {
    let zero_cost_revenue = cbpro_revenue + cache_revenue;
    let upstream_revenue = (revenue - zero_cost_revenue).max(Decimal::ZERO);
    if has_upstream_cost || (upstream_revenue.is_zero() && zero_cost_revenue > Decimal::ZERO) {
        CostCoverage::Ok
    } else if upstream_revenue > Decimal::ZERO && zero_cost_revenue > Decimal::ZERO {
        CostCoverage::Partial
    } else {
        CostCoverage::Unavailable
    }
}

/// 由日级 [`CostCoverage`] 推导窗级 `cost_status`。
#[must_use]
pub fn derive_window_cost_status(day_coverages: &[CostCoverage]) -> &'static str {
    if day_coverages.is_empty()
        || day_coverages
            .iter()
            .all(|&c| c == CostCoverage::Unavailable)
    {
        COST_STATUS_UNAVAILABLE
    } else if day_coverages.iter().all(|&c| c == CostCoverage::Ok) {
        COST_STATUS_OK
    } else {
        COST_STATUS_PARTIAL
    }
}

fn compute_margin_rate_pct(revenue: Decimal, cost: Decimal) -> Option<f64> {
    if revenue <= Decimal::ZERO {
        return None;
    }
    let pct = ((revenue - cost) * Decimal::from(100) / revenue)
        .round_dp_with_strategy(4, RoundingStrategy::MidpointAwayFromZero);
    pct.to_f64()
}

/// 单切片毛利率（百分比）：仅当 `coverage == CostCoverage::Ok` 且 `revenue > 0` 时返回；
/// `Partial` 与 `Unavailable` 一律返回 `None`，绝不虚报假 100% 毛利。
#[must_use]
pub fn slice_margin_rate_pct(
    coverage: CostCoverage,
    revenue: Decimal,
    cost: Decimal,
) -> Option<f64> {
    if coverage != CostCoverage::Ok {
        return None;
    }
    compute_margin_rate_pct(revenue, cost)
}

/// 单切片毛利额：仅当 `coverage == CostCoverage::Ok` 时返回，`Partial` 与 `Unavailable` 一律返回 `None`。
#[must_use]
pub fn slice_margin_amount(
    coverage: CostCoverage,
    revenue: Decimal,
    cost: Decimal,
) -> Option<String> {
    (coverage == CostCoverage::Ok).then(|| dec(revenue - cost))
}

fn derive_window_margin(
    day_coverages: &[CostCoverage],
    settled_revenue: Decimal,
    settled_cost: Decimal,
    has_settled_day: bool,
    rev_total: Decimal,
    cost_total: Decimal,
) -> (&'static str, Option<String>, Option<f64>) {
    let cost_status = derive_window_cost_status(day_coverages);
    match cost_status {
        COST_STATUS_OK => (
            COST_STATUS_OK,
            Some(dec(rev_total - cost_total)),
            compute_margin_rate_pct(rev_total, cost_total),
        ),
        COST_STATUS_PARTIAL if has_settled_day => (
            COST_STATUS_PARTIAL,
            Some(dec(settled_revenue - settled_cost)),
            compute_margin_rate_pct(settled_revenue, settled_cost),
        ),
        _ => (cost_status, None, None),
    }
}

fn shanghai_offset() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).expect("+08:00 offset")
}

#[must_use]
pub fn shanghai_today() -> NaiveDate {
    Utc::now().with_timezone(&shanghai_offset()).date_naive()
}

fn shanghai_day_start_utc(day: NaiveDate) -> DateTime<Utc> {
    shanghai_offset()
        .from_local_datetime(&day.and_time(chrono::NaiveTime::MIN))
        .single()
        .expect("unique +08 midnight")
        .with_timezone(&Utc)
}

fn money_window(start: NaiveDate, end: NaiveDate, label: String) -> MoneyWindow {
    let tz = shanghai_offset();
    let start_dt = tz
        .from_local_datetime(&start.and_hms_opt(0, 0, 0).expect("midnight"))
        .single()
        .expect("unique +08 start");
    let end_exclusive_day = end.succ_opt().unwrap_or(end);
    let end_dt = tz
        .from_local_datetime(
            &end_exclusive_day
                .and_hms_opt(0, 0, 0)
                .expect("next day midnight"),
        )
        .single()
        .expect("unique +08 end");
    MoneyWindow {
        start: start_dt.to_rfc3339(),
        end: end_dt.to_rfc3339(),
        semantics: MONEY_WINDOW_SEMANTICS,
        label,
    }
}

fn recent_days_window(days: i64) -> (NaiveDate, NaiveDate, MoneyWindow) {
    let days = days.clamp(1, 90);
    let end = shanghai_today();
    let start = end - Duration::days(days - 1);
    let label = format!("近 {days} 日");
    (start, end, money_window(start, end, label))
}

async fn load_tenant_labels(
    platform: &PgPool,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, (String, String)>, BillingError> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT id, tenant_code, COALESCE(name, '') AS name \
         FROM tenants WHERE id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(platform)
    .await
    .map_err(db_err("tenant labels for finance"))?;
    let mut map = HashMap::with_capacity(rows.len());
    for row in rows {
        let id: Uuid = row.get("id");
        let code: String = row.get("tenant_code");
        let name: String = row.get("name");
        map.insert(id, (code, name));
    }
    Ok(map)
}

async fn load_product_names(
    platform: &PgPool,
    product_ids: &[String],
) -> Result<HashMap<String, String>, BillingError> {
    if product_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT product_id, COALESCE(name, '') AS name FROM products WHERE product_id = ANY($1)",
    )
    .bind(product_ids)
    .fetch_all(platform)
    .await
    .map_err(db_err("product names for finance ranks"))?;
    let mut map = HashMap::with_capacity(rows.len());
    for row in rows {
        let id: String = row.get("product_id");
        let name: String = row.get("name");
        map.insert(id, name);
    }
    Ok(map)
}

async fn load_supplier_names(
    platform: &PgPool,
    codes: &[String],
) -> Result<HashMap<String, String>, BillingError> {
    if codes.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT supplier_code, COALESCE(name, '') AS name FROM suppliers WHERE supplier_code = ANY($1)",
    )
    .bind(codes)
    .fetch_all(platform)
    .await
    .map_err(db_err("supplier names for finance ranks"))?;
    let mut map = HashMap::with_capacity(rows.len());
    for row in rows {
        let code: String = row.get("supplier_code");
        let name: String = row.get("name");
        map.insert(code, name);
    }
    Ok(map)
}

/// 名称优先，其次编码；UUID 主键不得回落成裸 UUID 展示名。
fn pick_display_name(
    name: Option<&str>,
    code: Option<&str>,
    key: &str,
    key_is_uuid: bool,
) -> String {
    for candidate in [name, code].into_iter().flatten() {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if key_is_uuid {
        String::new()
    } else {
        key.to_string()
    }
}

fn round_days_remaining(avail: Decimal, avg_daily: Decimal) -> Option<f64> {
    if avg_daily <= Decimal::ZERO {
        return None;
    }
    let days =
        (avail / avg_daily).round_dp_with_strategy(1, RoundingStrategy::MidpointAwayFromZero);
    days.to_f64()
}

fn round_money_dec(v: Decimal) -> String {
    let rounded = v.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
    format!("{rounded:.2}")
}

/// 保留最多 6 位微元有效小数（去除尾随零），避免微元级日均消费被 2 位小数抹零。
fn round_micro_money_dec(v: Decimal) -> String {
    v.round_dp_with_strategy(6, RoundingStrategy::MidpointAwayFromZero)
        .normalize()
        .to_string()
}

/// 最近 `days` 天经营总览（默认 30）。
///
/// # Errors
///
/// 数据库查询失败时返回 [`BillingError::Database`]。
pub async fn finance_overview(pool: &PgPool, days: i64) -> Result<FinanceOverview, BillingError> {
    let (since, end, window) = recent_days_window(days);
    let rows = sqlx::query(
        "SELECT day, \
                COALESCE(SUM(revenue), 0)::numeric AS revenue, \
                COALESCE(SUM(cbpro_revenue), 0)::numeric AS cbpro_revenue, \
                COALESCE(SUM(cache_revenue), 0)::numeric AS cache_revenue, \
                COALESCE(SUM(saved_upstream_cost), 0)::numeric AS saved_upstream_cost, \
                COALESCE(SUM(cost), 0)::numeric AS cost, \
                COALESCE(BOOL_OR(has_cost), false) AS has_cost \
         FROM ( \
             SELECT day, revenue, cbpro_revenue, cache_revenue, saved_upstream_cost, cost, has_cost \
             FROM daily_revenue_cost \
             WHERE day >= $1 AND day <= $2 \
             UNION ALL \
             SELECT day, revenue, cbpro_revenue, cache_revenue, saved_upstream_cost, \
                    0::numeric(18, 6) AS cost, false AS has_cost \
             FROM daily_revenue_cost_delta \
             WHERE day >= $1 AND day <= $2 \
         ) combined \
         GROUP BY day ORDER BY day",
    )
    .bind(since)
    .bind(end)
    .fetch_all(pool)
    .await
    .map_err(db_err("finance overview"))?;

    let mut points = Vec::with_capacity(rows.len());
    let mut rev_total = Decimal::ZERO;
    let mut cbpro_rev_total = Decimal::ZERO;
    let mut saved_cost_total = Decimal::ZERO;
    let mut cost_total = Decimal::ZERO;
    let mut settled_revenue = Decimal::ZERO;
    let mut settled_cost = Decimal::ZERO;
    let mut has_settled_day = false;
    let mut day_coverages = Vec::with_capacity(rows.len());
    let mut inverted = Vec::new();
    for row in &rows {
        let day: NaiveDate = row.get("day");
        let revenue: Decimal = row.get("revenue");
        let cbpro_revenue: Decimal = row.get("cbpro_revenue");
        let cache_revenue: Decimal = row.get("cache_revenue");
        let saved_upstream_cost: Decimal = row.get("saved_upstream_cost");
        let cost: Decimal = row.get("cost");
        let has_cost: bool = row.get("has_cost");
        let coverage = classify_cost_coverage(revenue, cbpro_revenue, cache_revenue, has_cost);
        if !revenue.is_zero() || !cbpro_revenue.is_zero() || !cache_revenue.is_zero() || has_cost {
            day_coverages.push(coverage);
        }
        if coverage == CostCoverage::Ok {
            settled_revenue += revenue;
            settled_cost += cost;
            has_settled_day = true;
        }
        rev_total += revenue;
        cbpro_rev_total += cbpro_revenue;
        saved_cost_total += saved_upstream_cost;
        cost_total += cost;
        if has_cost && cost > revenue {
            inverted.push(day);
        }
        points.push(DailyFinancePoint {
            day,
            revenue: dec(revenue),
            cost: dec(cost),
            cost_status: coverage.as_str(),
            margin: slice_margin_amount(coverage, revenue, cost),
            margin_rate: slice_margin_rate_pct(coverage, revenue, cost),
            cbpro_revenue: dec(cbpro_revenue),
            saved_upstream_cost: dec(saved_upstream_cost),
        });
    }
    let (cost_status, margin_total, margin_rate) = derive_window_margin(
        &day_coverages,
        settled_revenue,
        settled_cost,
        has_settled_day,
        rev_total,
        cost_total,
    );
    Ok(FinanceOverview {
        window,
        days: points,
        revenue_total: dec(rev_total),
        cost_total: dec(cost_total),
        cost_status,
        margin_total,
        margin_rate,
        cbpro_revenue_total: dec(cbpro_rev_total),
        saved_upstream_cost_total: dec(saved_cost_total),
        inverted_days: inverted,
    })
}

struct RankRawRow {
    key: String,
    revenue: Decimal,
    cbpro_revenue: Decimal,
    cache_revenue: Decimal,
    cost: Decimal,
    has_cost: bool,
}

async fn rank_query(
    pool: &PgPool,
    since: NaiveDate,
    end: NaiveDate,
    dim_sql: &'static str,
    filter_sql: &'static str,
    limit: i64,
) -> Result<Vec<RankRawRow>, BillingError> {
    let mut builder = sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT ");
    builder.push(dim_sql);
    builder.push(
        " AS key, \
         COALESCE(SUM(revenue), 0)::numeric AS revenue, \
         COALESCE(SUM(cbpro_revenue), 0)::numeric AS cbpro_revenue, \
         COALESCE(SUM(cache_revenue), 0)::numeric AS cache_revenue, \
         COALESCE(SUM(saved_upstream_cost), 0)::numeric AS saved_upstream_cost, \
         COALESCE(SUM(cost), 0)::numeric AS cost, \
         COALESCE(BOOL_OR(has_cost), false) AS has_cost \
         FROM ( \
             SELECT day, tenant_id, product_id, supplier_code, \
                    revenue, cbpro_revenue, cache_revenue, saved_upstream_cost, cost, has_cost \
             FROM daily_revenue_cost \
             WHERE day >= ",
    );
    builder.push_bind(since);
    builder.push(" AND day <= ");
    builder.push_bind(end);
    builder.push(
        " UNION ALL \
             SELECT day, tenant_id, product_id, ''::varchar(100) AS supplier_code, \
                    revenue, cbpro_revenue, cache_revenue, saved_upstream_cost, \
                    0::numeric(18, 6) AS cost, false AS has_cost \
             FROM daily_revenue_cost_delta \
             WHERE day >= ",
    );
    builder.push_bind(since);
    builder.push(" AND day <= ");
    builder.push_bind(end);
    builder.push(" ) combined WHERE 1=1 ");
    builder.push(filter_sql);
    builder.push(" GROUP BY 1 HAVING ");
    builder.push(dim_sql);
    builder.push(" IS NOT NULL AND ");
    builder.push(dim_sql);
    builder.push("::text <> '' ORDER BY SUM(revenue) DESC, SUM(cost) DESC NULLS LAST LIMIT ");
    builder.push_bind(limit);
    let rows = builder
        .build()
        .fetch_all(pool)
        .await
        .map_err(db_err("finance ranks"))?;
    Ok(rows
        .into_iter()
        .map(|row| RankRawRow {
            key: row.get("key"),
            revenue: row.get("revenue"),
            cbpro_revenue: row.get("cbpro_revenue"),
            cache_revenue: row.get("cache_revenue"),
            cost: row.get("cost"),
            has_cost: row.get("has_cost"),
        })
        .collect())
}

fn to_rank_row(raw: RankRawRow, display_name: String, tenant_code: Option<String>) -> RankRow {
    let coverage = classify_cost_coverage(
        raw.revenue,
        raw.cbpro_revenue,
        raw.cache_revenue,
        raw.has_cost,
    );
    RankRow {
        key: raw.key,
        display_name,
        tenant_code,
        revenue: dec(raw.revenue),
        cost: dec(raw.cost),
        cost_status: coverage.as_str(),
        margin: slice_margin_amount(coverage, raw.revenue, raw.cost),
    }
}

/// 按租户 / 产品 / 供应商排行；每行必带 `display_name`，`key` 仅作复制 ID。
///
/// # Errors
///
/// 数据库查询失败时返回 [`BillingError::Database`]。
pub async fn finance_ranks(
    billing: &PgPool,
    platform: &PgPool,
    days: i64,
    limit: i64,
) -> Result<FinanceRanks, BillingError> {
    let limit = limit.clamp(1, 50);
    let (since, end, window) = recent_days_window(days);
    let by_tenant_raw = rank_query(
        billing,
        since,
        end,
        "tenant_id::text",
        "AND tenant_id <> '00000000-0000-0000-0000-000000000000'::uuid AND revenue <> 0",
        limit,
    )
    .await?;
    let tenant_ids: Vec<Uuid> = by_tenant_raw
        .iter()
        .filter_map(|r| Uuid::parse_str(&r.key).ok())
        .collect();
    let labels = load_tenant_labels(platform, &tenant_ids).await?;
    let by_tenant = by_tenant_raw
        .into_iter()
        .map(|raw| {
            let (code, name) = Uuid::parse_str(&raw.key)
                .ok()
                .and_then(|id| labels.get(&id).cloned())
                .map_or((None, None), |(c, n)| (Some(c), Some(n)));
            let display_name = pick_display_name(name.as_deref(), code.as_deref(), &raw.key, true);
            to_rank_row(raw, display_name, code)
        })
        .collect();

    let by_product_raw = rank_query(
        billing,
        since,
        end,
        "product_id",
        "AND product_id <> '' AND revenue <> 0",
        limit,
    )
    .await?;
    let product_ids: Vec<String> = by_product_raw.iter().map(|r| r.key.clone()).collect();
    let product_names = load_product_names(platform, &product_ids).await?;
    let by_product = by_product_raw
        .into_iter()
        .map(|raw| {
            let name = product_names.get(&raw.key).map(String::as_str);
            let display_name = pick_display_name(name, Some(&raw.key), &raw.key, false);
            to_rank_row(raw, display_name, None)
        })
        .collect();

    let by_supplier_raw = rank_query(
        billing,
        since,
        end,
        "supplier_code",
        "AND supplier_code <> '' AND (cost <> 0 OR has_cost)",
        limit,
    )
    .await?;
    let supplier_codes: Vec<String> = by_supplier_raw.iter().map(|r| r.key.clone()).collect();
    let supplier_names = load_supplier_names(platform, &supplier_codes).await?;
    let by_supplier = by_supplier_raw
        .into_iter()
        .map(|raw| {
            let name = supplier_names.get(&raw.key).map(String::as_str);
            let display_name = pick_display_name(name, Some(&raw.key), &raw.key, false);
            to_rank_row(raw, display_name, None)
        })
        .collect();

    Ok(FinanceRanks {
        window,
        by_tenant,
        by_product,
        by_supplier,
    })
}

/// 账户余额、近窗充值与可用天数预测；附带租户展示名。
///
/// # Errors
///
/// 数据库查询失败时返回 [`BillingError::Database`]。
pub async fn finance_balances(
    billing: &PgPool,
    platform: &PgPool,
    limit: i64,
) -> Result<Vec<BalanceRow>, BillingError> {
    let limit = limit.clamp(1, 200);
    let since = shanghai_today() - Duration::days(7);
    let rows = sqlx::query(
        "WITH spend AS ( \
            SELECT tenant_id, COALESCE(SUM(revenue), 0)::numeric / 7 AS avg_daily \
            FROM ( \
                SELECT tenant_id, revenue \
                FROM daily_revenue_cost \
                WHERE day >= $1 AND tenant_id <> $3::uuid \
                UNION ALL \
                SELECT tenant_id, revenue \
                FROM daily_revenue_cost_delta \
                WHERE day >= $1 AND tenant_id <> $3::uuid \
            ) combined \
            GROUP BY tenant_id \
         ), recharge AS ( \
            SELECT tenant_id, COALESCE(SUM(amount), 0)::numeric AS recent \
            FROM ledger_entries \
            WHERE entry_type = 'RECHARGE' AND created_at >= NOW() - INTERVAL '30 days' \
            GROUP BY tenant_id \
         ) \
         SELECT a.tenant_id, a.balance, a.credit_limit, a.available_balance, a.status, \
                COALESCE(r.recent, 0)::numeric AS recent_recharge, \
                COALESCE(s.avg_daily, 0)::numeric AS avg_daily_spend \
         FROM tenant_accounts a \
         LEFT JOIN spend s ON s.tenant_id = a.tenant_id \
         LEFT JOIN recharge r ON r.tenant_id = a.tenant_id \
         ORDER BY a.available_balance ASC \
         LIMIT $2",
    )
    .bind(since)
    .bind(limit)
    .bind(ZERO_TENANT)
    .fetch_all(billing)
    .await
    .map_err(db_err("finance balances"))?;

    let ids: Vec<Uuid> = rows.iter().map(|row| row.get("tenant_id")).collect();
    let labels = load_tenant_labels(platform, &ids).await?;

    Ok(rows
        .into_iter()
        .map(|row| {
            let tenant_id: Uuid = row.get("tenant_id");
            let avail: Decimal = row.get("available_balance");
            let avg: Decimal = row.get("avg_daily_spend");
            let days_remaining = round_days_remaining(avail, avg);
            let (tenant_code, tenant_name) = labels
                .get(&tenant_id)
                .cloned()
                .map_or((None, None), |(c, n)| (Some(c), Some(n)));
            BalanceRow {
                tenant_id: tenant_id.to_string(),
                tenant_code,
                tenant_name,
                balance: round_money_dec(row.get("balance")),
                credit_limit: round_money_dec(row.get("credit_limit")),
                available_balance: round_money_dec(avail),
                status: row.get("status"),
                recent_recharge: round_money_dec(row.get("recent_recharge")),
                avg_daily_spend: round_micro_money_dec(avg),
                days_remaining,
            }
        })
        .collect())
}

/// 租户窗内消费 / 平台对该租户收入（同一 MV 切片）。
///
/// # Errors
///
/// - `from > to` 时返回 [`BillingError::Validation`]
/// - 数据库失败返回 [`BillingError::Database`]
pub async fn tenant_spend(
    billing: &PgPool,
    platform: &PgPool,
    tenant_id: Uuid,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<TenantSpend, BillingError> {
    if from > to {
        return Err(BillingError::Validation("from 必须小于等于 to".to_string()));
    }
    let span_days = (to - from).num_days() + 1;
    if span_days > 90 {
        return Err(BillingError::Validation("时间窗最长 90 日".to_string()));
    }
    let label = format!("{from} ~ {to}");
    let window = money_window(from, to, label);

    let labels = load_tenant_labels(platform, &[tenant_id]).await?;
    let (tenant_code, tenant_name) = labels
        .get(&tenant_id)
        .cloned()
        .unwrap_or_else(|| (tenant_id.to_string(), String::new()));

    let rows = sqlx::query(
        "SELECT day, \
                COALESCE(SUM(revenue), 0)::numeric AS revenue, \
                COALESCE(SUM(cbpro_revenue), 0)::numeric AS cbpro_revenue, \
                COALESCE(SUM(cache_revenue), 0)::numeric AS cache_revenue, \
                COALESCE(SUM(saved_upstream_cost), 0)::numeric AS saved_upstream_cost, \
                COALESCE(SUM(cost), 0)::numeric AS cost, \
                COALESCE(BOOL_OR(has_cost), false) AS has_cost \
         FROM ( \
             SELECT day, revenue, cbpro_revenue, cache_revenue, saved_upstream_cost, cost, has_cost \
             FROM daily_revenue_cost \
             WHERE tenant_id = $1 AND day >= $2 AND day <= $3 \
             UNION ALL \
             SELECT day, revenue, cbpro_revenue, cache_revenue, saved_upstream_cost, \
                    0::numeric(18, 6) AS cost, false AS has_cost \
             FROM daily_revenue_cost_delta \
             WHERE tenant_id = $1 AND day >= $2 AND day <= $3 \
         ) combined \
         GROUP BY day ORDER BY day",
    )
    .bind(tenant_id)
    .bind(from)
    .bind(to)
    .fetch_all(billing)
    .await
    .map_err(db_err("tenant spend"))?;

    let mut revenue = Decimal::ZERO;
    let mut cost = Decimal::ZERO;
    let mut settled_revenue = Decimal::ZERO;
    let mut settled_cost = Decimal::ZERO;
    let mut has_settled_day = false;
    let mut day_coverages = Vec::with_capacity(rows.len());

    for row in &rows {
        let day_rev: Decimal = row.get("revenue");
        let day_cbpro: Decimal = row.get("cbpro_revenue");
        let day_cache: Decimal = row.get("cache_revenue");
        let day_cost: Decimal = row.get("cost");
        let has_cost: bool = row.get("has_cost");
        let coverage = classify_cost_coverage(day_rev, day_cbpro, day_cache, has_cost);
        if !day_rev.is_zero() || !day_cbpro.is_zero() || !day_cache.is_zero() || has_cost {
            day_coverages.push(coverage);
        }
        if coverage == CostCoverage::Ok {
            settled_revenue += day_rev;
            settled_cost += day_cost;
            has_settled_day = true;
        }
        revenue += day_rev;
        cost += day_cost;
    }

    // 上游成本挂在全零 UUID；纯回源切片无成本行 → unavailable（禁止假 100% 毛利），全 cbpro/cache 切片 → ok。
    let (cost_status, margin_total, margin_rate) = derive_window_margin(
        &day_coverages,
        settled_revenue,
        settled_cost,
        has_settled_day,
        revenue,
        cost,
    );
    let amount = dec(revenue);
    Ok(TenantSpend {
        window,
        tenant_id: tenant_id.to_string(),
        tenant_code,
        tenant_name,
        tenant_spend: amount.clone(),
        revenue_platform: amount,
        cost_total: dec(cost),
        cost_status,
        margin_total,
        margin_rate,
    })
}

/// 对账日历（按日汇总 discrepancies 状态）。
///
/// # Errors
///
/// 数据库查询失败时返回 [`BillingError::Database`]。
pub async fn reconcile_calendar(
    pool: &PgPool,
    days: i64,
) -> Result<Vec<ReconcileCalendarDay>, BillingError> {
    let days = days.clamp(1, 90);
    let since = shanghai_today() - Duration::days(days - 1);
    let rows = sqlx::query(
        "SELECT reconciliation_date AS day, \
                COUNT(*) FILTER (WHERE status IN ('flagged', 'acknowledged'))::bigint AS open_count, \
                COUNT(*) FILTER (WHERE status IN ('resolved', 'ok'))::bigint AS resolved_count, \
                COUNT(*) FILTER (WHERE status = 'error')::bigint AS error_count \
         FROM reconciliation_discrepancies \
         WHERE reconciliation_date >= $1 \
         GROUP BY reconciliation_date ORDER BY reconciliation_date",
    )
    .bind(since)
    .fetch_all(pool)
    .await
    .map_err(db_err("reconcile calendar"))?;

    Ok(rows
        .into_iter()
        .map(|row| {
            let open_count: i64 = row.get("open_count");
            let resolved_count: i64 = row.get("resolved_count");
            let error_count: i64 = row.get("error_count");
            let status = if error_count > 0 {
                "error"
            } else if open_count > 0 {
                "open"
            } else if resolved_count > 0 {
                "ok"
            } else {
                "empty"
            }
            .to_string();
            ReconcileCalendarDay {
                day: row.get("day"),
                open_count,
                resolved_count,
                error_count,
                status,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    #[test]
    fn classify_cost_coverage_ok_partial_unavailable() {
        // 1. 有上游结算成本 -> Ok（含常规日、零收入亏损日）
        assert_eq!(
            classify_cost_coverage(d("100"), d("0"), d("0"), true),
            CostCoverage::Ok
        );
        assert_eq!(
            classify_cost_coverage(d("0"), d("0"), d("0"), true),
            CostCoverage::Ok
        );
        assert_eq!(
            classify_cost_coverage(d("100"), d("40"), d("10"), true),
            CostCoverage::Ok
        );

        // 2. 无上游成本但 100% 由 cbpro / cache 零回源承接 -> Ok
        assert_eq!(
            classify_cost_coverage(d("100"), d("100"), d("0"), false),
            CostCoverage::Ok
        );
        assert_eq!(
            classify_cost_coverage(d("100"), d("60"), d("40"), false),
            CostCoverage::Ok
        );

        // 3. 混合未结算回源收入与确定零成本直出收入 -> Partial
        assert_eq!(
            classify_cost_coverage(d("100"), d("40"), d("0"), false),
            CostCoverage::Partial
        );
        assert_eq!(
            classify_cost_coverage(d("100"), d("0"), d("20"), false),
            CostCoverage::Partial
        );

        // 4. 其余无成本场景 -> Unavailable
        assert_eq!(
            classify_cost_coverage(d("100"), d("0"), d("0"), false),
            CostCoverage::Unavailable
        );
        assert_eq!(
            classify_cost_coverage(d("0"), d("0"), d("0"), false),
            CostCoverage::Unavailable
        );
    }

    #[test]
    fn derive_window_cost_status_transitions() {
        assert_eq!(derive_window_cost_status(&[]), COST_STATUS_UNAVAILABLE);
        assert_eq!(
            derive_window_cost_status(&[CostCoverage::Unavailable, CostCoverage::Unavailable]),
            COST_STATUS_UNAVAILABLE
        );
        assert_eq!(
            derive_window_cost_status(&[CostCoverage::Ok, CostCoverage::Ok]),
            COST_STATUS_OK
        );
        assert_eq!(
            derive_window_cost_status(&[CostCoverage::Ok, CostCoverage::Unavailable]),
            COST_STATUS_PARTIAL
        );
        assert_eq!(
            derive_window_cost_status(&[CostCoverage::Partial]),
            COST_STATUS_PARTIAL
        );
    }

    #[test]
    fn single_slice_partial_and_unavailable_never_inflate_margin() {
        assert!(slice_margin_amount(CostCoverage::Unavailable, d("100"), d("0")).is_none());
        assert!(slice_margin_rate_pct(CostCoverage::Unavailable, d("100"), d("0")).is_none());

        assert!(slice_margin_amount(CostCoverage::Partial, d("100"), d("0")).is_none());
        assert!(slice_margin_rate_pct(CostCoverage::Partial, d("100"), d("0")).is_none());

        // 100% CBPro 直出切片 -> Ok，真实 100% 毛利
        let cbpro_coverage = classify_cost_coverage(d("80"), d("80"), d("0"), false);
        assert_eq!(cbpro_coverage, CostCoverage::Ok);
        assert_eq!(
            slice_margin_amount(cbpro_coverage, d("80"), d("0")).as_deref(),
            Some("80")
        );
        let rate = slice_margin_rate_pct(cbpro_coverage, d("80"), d("0")).unwrap();
        assert!((rate - 100.0).abs() < 1e-9);
    }

    #[test]
    fn single_slice_ok_margin_and_supplier_cost_row() {
        let ok_rate = slice_margin_rate_pct(CostCoverage::Ok, d("100"), d("40")).unwrap();
        assert!((ok_rate - 60.0).abs() < 1e-9);
        assert_eq!(
            slice_margin_amount(CostCoverage::Ok, d("100"), d("40")).as_deref(),
            Some("60")
        );
        assert!(slice_margin_rate_pct(CostCoverage::Ok, d("0"), d("1")).is_none());

        // 供应商结算行（revenue=0, has_cost=true）-> Ok，margin 为负成本，margin_rate=None
        let supplier_row = to_rank_row(
            RankRawRow {
                key: "sup_a".to_string(),
                revenue: d("0"),
                cbpro_revenue: d("0"),
                cache_revenue: d("0"),
                cost: d("25.5"),
                has_cost: true,
            },
            "供应商 A".to_string(),
            None,
        );
        assert_eq!(supplier_row.cost_status, COST_STATUS_OK);
        assert_eq!(supplier_row.margin.as_deref(), Some("-25.5"));

        // 混合未结算回源的租户排行切片 -> Partial，margin=None
        let mixed_tenant_row = to_rank_row(
            RankRawRow {
                key: "t_1".to_string(),
                revenue: d("100"),
                cbpro_revenue: d("30"),
                cache_revenue: d("0"),
                cost: d("0"),
                has_cost: false,
            },
            "租户 1".to_string(),
            Some("t1".to_string()),
        );
        assert_eq!(mixed_tenant_row.cost_status, COST_STATUS_PARTIAL);
        assert!(mixed_tenant_row.margin.is_none());
    }

    #[test]
    fn window_partial_aggregates_settled_ok_days_only() {
        // Day 1: Ok (rev=100, cost=40); Day 2: Partial (rev=200, cost=0); Day 3: Unavailable (rev=50, cost=0)
        let (status, margin, rate) = derive_window_margin(
            &[
                CostCoverage::Ok,
                CostCoverage::Partial,
                CostCoverage::Unavailable,
            ],
            d("100"),
            d("40"),
            true,
            d("350"),
            d("40"),
        );
        assert_eq!(status, COST_STATUS_PARTIAL);
        assert_eq!(margin.as_deref(), Some("60"));
        assert!((rate.unwrap() - 60.0).abs() < 1e-9);

        // 窗内无任何 Ok 日时（如全为 Partial 或 Partial + Unavailable），margin_total 与 margin_rate 均为 None
        let (status_none, margin_none, rate_none) = derive_window_margin(
            &[CostCoverage::Partial, CostCoverage::Unavailable],
            Decimal::ZERO,
            Decimal::ZERO,
            false,
            d("250"),
            Decimal::ZERO,
        );
        assert_eq!(status_none, COST_STATUS_PARTIAL);
        assert!(margin_none.is_none());
        assert!(rate_none.is_none());
    }

    #[test]
    fn pick_display_name_never_exposes_bare_uuid() {
        let uuid = "28467749-3701-4a13-9abc-1234567890ab";
        assert_eq!(
            pick_display_name(Some("演示租户"), Some("demo"), uuid, true),
            "演示租户"
        );
        assert_eq!(pick_display_name(None, Some("demo"), uuid, true), "demo");
        assert_eq!(pick_display_name(None, None, uuid, true), "");
        assert_eq!(pick_display_name(None, None, "80000001", false), "80000001");
        assert_eq!(
            pick_display_name(Some("身份证核验"), None, "80000001", false),
            "身份证核验"
        );
    }

    #[test]
    fn round_days_remaining_one_decimal() {
        assert_eq!(round_days_remaining(d("38.428811455"), d("1")), Some(38.4));
        assert!(round_days_remaining(d("100"), d("0")).is_none());
        assert_eq!(round_money_dec(d("12.345")), "12.35");
        assert_eq!(round_micro_money_dec(d("0.0001234")), "0.000123");
        assert_eq!(round_micro_money_dec(d("0.001000")), "0.001");
        let w = money_window(
            NaiveDate::from_ymd_opt(2026, 11, 10).unwrap(),
            NaiveDate::from_ymd_opt(2026, 11, 10).unwrap(),
            "test".to_string(),
        );
        assert_eq!(w.start, "2026-11-10T00:00:00+08:00");
        assert_eq!(w.end, "2026-11-11T00:00:00+08:00");
    }

    #[tokio::test]
    async fn sync_daily_upstream_cost_only_range_preserves_empty_supplier_revenue_rows() {
        assert_eq!(DAILY_REVENUE_COST_SYNC_LOCK_KEY, 0x4d41_5a42_5249_4452);
        assert_eq!(ZERO_TENANT, Uuid::nil());

        let prod_src = include_str!("finance_ops.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source before tests");

        let sync_window_fn = prod_src
            .split("pub async fn sync_daily_revenue_cost_window")
            .nth(1)
            .and_then(|s| {
                s.split("async fn sync_daily_upstream_cost_only_range")
                    .next()
            })
            .expect("sync_daily_revenue_cost_window body");
        assert!(sync_window_fn.contains("pg_advisory_xact_lock($1)"));
        assert!(sync_window_fn.contains("DAILY_REVENUE_COST_SYNC_LOCK_KEY"));

        let cost_range_fn = prod_src
            .split("async fn sync_daily_upstream_cost_only_range")
            .nth(1)
            .and_then(|s| s.split("fn dec(v: Decimal)").next())
            .expect("sync_daily_upstream_cost_only_range body");

        assert!(
            cost_range_fn.contains("DELETE FROM daily_revenue_cost"),
            "must delete stale upstream cost rows in range"
        );
        assert!(
            cost_range_fn.contains("supplier_code <> ''")
                && cost_range_fn.contains("has_cost = true"),
            "DELETE guard must preserve supplier_code = '' revenue rows"
        );
        assert!(
            cost_range_fn.contains("'00000000-0000-0000-0000-000000000000'::uuid AS tenant_id")
                && cost_range_fn.contains("''::varchar(100) AS product_id")
                && cost_range_fn.contains("0::numeric(18, 6) AS revenue")
                && cost_range_fn.contains("true AS has_cost"),
            "INSERT must target zero-tenant/empty-product upstream cost slice with zero revenue"
        );
        assert!(
            cost_range_fn
                .contains("ON CONFLICT (day, tenant_id, product_id, supplier_code) DO UPDATE")
                && cost_range_fn.contains("SET cost = EXCLUDED.cost, has_cost = true"),
            "UPSERT must only update cost and has_cost without overwriting revenue"
        );

        let lazy_db = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy("postgres://u:p@127.0.0.1:1/mazbri")
            .expect("lazy db");
        let start = NaiveDate::from_ymd_opt(2026, 12, 18).expect("date");
        let end = NaiveDate::from_ymd_opt(2026, 12, 17).expect("date");
        sync_daily_revenue_cost_window(&lazy_db, start, end)
            .await
            .expect("inverted day range must short-circuit before DB");
    }
}
