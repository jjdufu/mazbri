use crate::upstream_contract::{BYPASS_CONTRACT_ID, grpc_path_for_contract};
use mazbri_core::num::SaturatingFrom;
use mazbri_core::{
    AdapterKind, AuthProfile, SupplierConfig, parse_channel_config_egress,
};
use mazbri_routing::{
    CandidateChannel, ChannelRateLimitOverrides, RouteEngine, RouteKey, SwitchCondition,
};
use serde::Deserialize as _;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

pub type GatewayCandidateChannel = CandidateChannel<PreparedChannel>;

static BYPASS_CONTRACT_ARC: LazyLock<Arc<str>> = LazyLock::new(|| Arc::from(BYPASS_CONTRACT_ID));
static MICROSERVICE_MODE_ARC: LazyLock<Arc<str>> = LazyLock::new(|| Arc::from("microservice"));

#[derive(Clone, Default)]
pub struct GatewayRouteEngine {
    inner: RouteEngine<PreparedChannel>,
    tenant_overrides: HashMap<Arc<str>, HashSet<Arc<str>>>,
}

/// 单条 `Transparent` 渠道的 bypass 预热条目（含去重所需 hash 与保活标记）。
#[derive(Debug, Clone)]
pub struct TransparentWarmupChannel {
    pub item: mazbri_upstream_contracts::shared::WarmupChannelItem,
    pub supplier_hash: Arc<str>,
    pub egress_hash: Arc<str>,
    pub needs_keepalive: bool,
}

impl GatewayRouteEngine {
    #[must_use]
    pub fn from_scoped_routes(
        routes: HashMap<RouteKey, Vec<GatewayCandidateChannel>>,
        tenant_overrides: HashMap<Arc<str>, HashSet<Arc<str>>>,
    ) -> Self {
        Self {
            inner: RouteEngine::with_scoped_routes(routes),
            tenant_overrides,
        }
    }

    #[must_use]
    pub fn has_tenant_override(&self, tenant_id: &str, product_id: &str) -> bool {
        self.tenant_overrides
            .get(tenant_id)
            .is_some_and(|products| products.contains(product_id))
    }

    /// 收集全量路由中去重后的 `Transparent` 预热渠道项（按 `(channel_id, supplier_hash, egress_hash)` 去重）。
    #[must_use]
    pub fn unique_transparent_warmup_items(
        &self,
        ws_connections_per_channel: u32,
    ) -> Vec<TransparentWarmupChannel> {
        let mut seen: HashSet<(Arc<str>, Arc<str>, Arc<str>)> = HashSet::new();
        let mut items = Vec::new();
        self.inner.for_each_candidate_channel(|channel| {
            let PreparedChannel::Transparent {
                adapter,
                supplier_json,
                supplier_hash,
                egress_json,
                egress_hash,
                needs_keepalive,
                ..
            } = &channel.prepared
            else {
                return;
            };
            let dedup_key = (
                Arc::clone(&channel.channel_id),
                Arc::clone(supplier_hash),
                Arc::clone(egress_hash),
            );
            if !seen.insert(dedup_key) {
                return;
            }
            let ws_connections = if adapter.as_ref() == "ws_unary" {
                ws_connections_per_channel
            } else {
                0
            };
            items.push(TransparentWarmupChannel {
                item: mazbri_upstream_contracts::shared::WarmupChannelItem {
                    supplier_id: channel.supplier_id.to_string(),
                    supplier_code: channel.supplier_code.to_string(),
                    channel_id: channel.channel_id.to_string(),
                    channel_code: channel.channel_code.to_string(),
                    supplier_config_hash: supplier_hash.to_string(),
                    supplier_config_json: supplier_json.to_string(),
                    egress_spec_hash: egress_hash.to_string(),
                    egress_spec_json: egress_json.to_string(),
                    ws_connections,
                },
                supplier_hash: Arc::clone(supplier_hash),
                egress_hash: Arc::clone(egress_hash),
                needs_keepalive: *needs_keepalive,
            });
        });
        items.sort_by(|a, b| a.item.channel_id.cmp(&b.item.channel_id));
        items
    }
}

impl std::ops::Deref for GatewayRouteEngine {
    type Target = RouteEngine<PreparedChannel>;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

/// 路由加载期预解析与预计算的通道执行配置（请求热路径零反序列化、零 SHA-256）。
#[derive(Debug, Clone)]
pub enum PreparedChannel {
    Transparent {
        adapter: Arc<str>,
        timeout_ms: u64,
        supplier_json: Arc<str>,
        supplier_hash: Arc<str>,
        egress_json: Arc<str>,
        egress_hash: Arc<str>,
        needs_keepalive: bool,
    },
    Microservice {
        contract_id: Arc<str>,
        timeout_secs: u64,
    },
    Invalid {
        error: Arc<str>,
        unknown_contract_id: Option<Arc<str>>,
        mode_hint: Arc<str>,
        contract_hint: Arc<str>,
    },
}

impl Default for PreparedChannel {
    fn default() -> Self {
        Self::Invalid {
            error: Arc::from("unprepared channel"),
            unknown_contract_id: None,
            mode_hint: Arc::from("unknown"),
            contract_hint: Arc::from("unknown"),
        }
    }
}

impl PreparedChannel {
    #[must_use]
    pub fn mode_and_contract_hint(&self) -> (&str, &str) {
        match self {
            Self::Transparent { adapter, .. } => (adapter.as_ref(), BYPASS_CONTRACT_ID),
            Self::Microservice { contract_id, .. } => ("microservice", contract_id.as_ref()),
            Self::Invalid {
                mode_hint,
                contract_hint,
                ..
            } => (mode_hint.as_ref(), contract_hint.as_ref()),
        }
    }

    #[must_use]
    pub fn mode_and_contract_arc(&self) -> (Arc<str>, Arc<str>) {
        match self {
            Self::Transparent { adapter, .. } => {
                (Arc::clone(adapter), Arc::clone(&BYPASS_CONTRACT_ARC))
            }
            Self::Microservice { contract_id, .. } => {
                (Arc::clone(&MICROSERVICE_MODE_ARC), Arc::clone(contract_id))
            }
            Self::Invalid {
                mode_hint,
                contract_hint,
                ..
            } => (Arc::clone(mode_hint), Arc::clone(contract_hint)),
        }
    }
}

fn sha256_hex(json: &str) -> Arc<str> {
    let digest = Sha256::digest(json.as_bytes());
    Arc::from(hex::encode(digest))
}

#[must_use]
pub fn prepare_channel(supplier_config: &Value, channel_config: &Value) -> PreparedChannel {
    let cfg = match SupplierConfig::deserialize(supplier_config) {
        Ok(cfg) => cfg,
        Err(e) => {
            return PreparedChannel::Invalid {
                error: Arc::from(format!("invalid supplier_config JSON: {e}")),
                unknown_contract_id: None,
                mode_hint: Arc::from("unknown"),
                contract_hint: Arc::from("unknown"),
            };
        }
    };
    let timeout_secs = cfg
        .timeouts
        .as_ref()
        .and_then(|t| t.total_ms)
        .map_or(0, |ms| ms.div_ceil(1000).max(1));

    if cfg.is_transparent() {
        let spec = match parse_channel_config_egress(channel_config) {
            Ok(spec) => spec,
            Err(e) => {
                return PreparedChannel::Invalid {
                    error: Arc::from(e.to_string()),
                    unknown_contract_id: None,
                    mode_hint: Arc::from("transparent"),
                    contract_hint: Arc::from(BYPASS_CONTRACT_ID),
                };
            }
        };
        let egress_json_str = serde_json::to_string(&spec).unwrap_or_else(|_| "{}".into());
        let supplier_json_str = serde_json::to_string(&cfg).unwrap_or_else(|_| "{}".into());
        let egress_hash = sha256_hex(&egress_json_str);
        let supplier_hash = sha256_hex(&supplier_json_str);
        let timeout_ms = spec
            .timeout_ms
            .or_else(|| cfg.timeouts.as_ref().and_then(|t| t.total_ms))
            .unwrap_or(timeout_secs.saturating_mul(1000));
        let adapter: Arc<str> = Arc::from(spec.adapter.as_str());
        let is_ws = spec.adapter_kind() == Ok(AdapterKind::WsUnary);
        let has_issued_token = spec
            .auth
            .as_ref()
            .and_then(|a| a.profile_kind().ok())
            .is_some_and(|p| {
                matches!(
                    p,
                    AuthProfile::OauthCcForm | AuthProfile::Gettoken | AuthProfile::Jwt
                )
            });
        return PreparedChannel::Transparent {
            adapter,
            timeout_ms,
            supplier_json: Arc::from(supplier_json_str),
            supplier_hash,
            egress_json: Arc::from(egress_json_str),
            egress_hash,
            needs_keepalive: is_ws || has_issued_token,
        };
    }

    if cfg.is_microservice() {
        let Some(id) = cfg
            .contract_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return PreparedChannel::Invalid {
                error: Arc::from("microservice supplier missing config.contract_id"),
                unknown_contract_id: None,
                mode_hint: Arc::from("microservice"),
                contract_hint: Arc::from("unknown"),
            };
        };
        if let Err(e) = grpc_path_for_contract(id) {
            return PreparedChannel::Invalid {
                error: Arc::from(format!("upstream contract error: {e}")),
                unknown_contract_id: Some(Arc::from(id)),
                mode_hint: Arc::from("microservice"),
                contract_hint: Arc::from(id),
            };
        }
        let contract_id: Arc<str> = Arc::from(id);
        return PreparedChannel::Microservice {
            contract_id,
            timeout_secs,
        };
    }

    PreparedChannel::Invalid {
        error: Arc::from(format!(
            "invalid upstream_type: '{}' (expect transparent|microservice)",
            cfg.upstream_type
        )),
        unknown_contract_id: None,
        mode_hint: Arc::from("unknown"),
        contract_hint: Arc::from("unknown"),
    }
}

#[derive(Debug, Clone)]
struct RouteSourceRow {
    tenant_route_key: Option<String>,
    product_id: String,
    channel_id: String,
    channel_code: String,
    channel_name: String,
    supplier_id: String,
    supplier_code: String,
    supplier_name: String,
    supplier_upstream_url: String,
    supplier_config: Value,
    channel_config: Value,
    path_prefix: String,
    qps_limit: i32,
    cost_price: String,
    channel_order: i32,
    switch_condition: Value,
    version_tag: Option<String>,
    weight: Option<i32>,
}

const LOAD_ROUTES_SQL: &str = r"
    WITH ranked_rules AS (
        SELECT
            rr.id,
            rr.tenant_id,
            rr.product_id,
            ROW_NUMBER() OVER (
                PARTITION BY rr.tenant_id, rr.product_id
                ORDER BY rr.priority ASC, rr.created_at DESC
            ) AS rule_rank
        FROM route_rules rr
        WHERE rr.status = 'active'
    )
    SELECT
        rr.tenant_id::text AS tenant_route_key,
        p.product_external_id,
        c.channel_id,
        c.channel_code,
        c.channel_name,
        s.supplier_id,
        s.supplier_code,
        s.supplier_name,
        s.supplier_upstream_url,
        s.supplier_config,
        c.channel_config,
        c.path_prefix,
        c.qps_limit,
        c.cost_price,
        rcb.channel_order,
        rcb.switch_condition,
        rcb.version_tag,
        rcb.weight
    FROM ranked_rules rr
    JOIN (
        SELECT id, product_id AS product_external_id, enabled
        FROM products
    ) p ON p.id = rr.product_id
    JOIN route_channel_bindings rcb ON rcb.route_rule_id = rr.id
    JOIN (
        SELECT
            id,
            id::text AS channel_id,
            channel_code,
            name AS channel_name,
            supplier_id,
            config AS channel_config,
            path_prefix,
            qps_limit,
            cost_price::text AS cost_price,
            status
        FROM channels
    ) c ON c.id = rcb.channel_id
    JOIN (
        SELECT
            id,
            id::text AS supplier_id,
            supplier_code,
            name AS supplier_name,
            upstream_url AS supplier_upstream_url,
            config AS supplier_config,
            status
        FROM suppliers
    ) s ON s.id = c.supplier_id
    WHERE rr.rule_rank = 1
      AND p.enabled = true
      AND c.status = 'active'
      AND s.status = 'active'
    ORDER BY rr.tenant_id NULLS LAST, p.product_external_id, rcb.channel_order ASC
";

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn load_route_engine(pool: &PgPool) -> anyhow::Result<GatewayRouteEngine> {
    let rows = sqlx::query(LOAD_ROUTES_SQL).fetch_all(pool).await?;
    let rows = rows
        .iter()
        .map(map_route_source_row)
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    let (routes, tenant_overrides) = build_route_map(rows)?;
    Ok(GatewayRouteEngine::from_scoped_routes(
        routes,
        tenant_overrides,
    ))
}

fn map_route_source_row(row: &sqlx::postgres::PgRow) -> Result<RouteSourceRow, sqlx::Error> {
    Ok(RouteSourceRow {
        tenant_route_key: row.try_get("tenant_route_key")?,
        product_id: row.try_get("product_external_id")?,
        channel_id: row.try_get("channel_id")?,
        channel_code: row.try_get("channel_code")?,
        channel_name: row.try_get("channel_name")?,
        supplier_id: row.try_get("supplier_id")?,
        supplier_code: row.try_get("supplier_code")?,
        supplier_name: row.try_get("supplier_name")?,
        supplier_upstream_url: row.try_get("supplier_upstream_url")?,
        supplier_config: row.try_get("supplier_config").unwrap_or(Value::Null),
        channel_config: row.try_get("channel_config").unwrap_or(Value::Null),
        path_prefix: row.try_get("path_prefix")?,
        qps_limit: row.try_get("qps_limit")?,
        cost_price: row.try_get("cost_price")?,
        channel_order: row.try_get("channel_order")?,
        switch_condition: row.try_get("switch_condition")?,
        version_tag: row.try_get("version_tag")?,
        weight: row.try_get("weight")?,
    })
}

type RouteMapPair = (
    HashMap<RouteKey, Vec<GatewayCandidateChannel>>,
    HashMap<Arc<str>, HashSet<Arc<str>>>,
);

fn build_route_map(rows: Vec<RouteSourceRow>) -> anyhow::Result<RouteMapPair> {
    let mut routes: HashMap<RouteKey, Vec<GatewayCandidateChannel>> = HashMap::new();
    let mut tenant_overrides: HashMap<Arc<str>, HashSet<Arc<str>>> = HashMap::new();
    for row in rows {
        let product_id: Arc<str> = Arc::from(row.product_id);
        let key = match row.tenant_route_key {
            Some(tenant_route_key) => {
                let tenant_key: Arc<str> = Arc::from(tenant_route_key);
                tenant_overrides
                    .entry(Arc::clone(&tenant_key))
                    .or_default()
                    .insert(Arc::clone(&product_id));
                RouteKey::tenant_product(tenant_key, product_id)
            }
            None => RouteKey::product_default(product_id),
        };
        let rate_limit = ChannelRateLimitOverrides::from_channel_config(&row.channel_config);
        let prepared = prepare_channel(&row.supplier_config, &row.channel_config);
        let switch_condition = parse_switch_condition(&row.channel_id, row.switch_condition)?;
        routes.entry(key).or_default().push(CandidateChannel {
            channel_id: Arc::from(row.channel_id),
            channel_code: Arc::from(row.channel_code),
            channel_name: row.channel_name,
            supplier_id: Arc::from(row.supplier_id),
            supplier_code: Arc::from(row.supplier_code),
            supplier_name: row.supplier_name,
            supplier_upstream_url: Arc::from(row.supplier_upstream_url),
            path_prefix: Arc::from(row.path_prefix),
            switch_condition,
            order: u32::saturating_from(row.channel_order.max(0)),
            version_tag: row.version_tag,
            weight: row.weight.map(|w| u32::saturating_from(w.max(0))),
            qps_limit: row.qps_limit.max(0),
            cost_price: Arc::from(row.cost_price),
            rate_limit,
            prepared,
        });
    }
    Ok((routes, tenant_overrides))
}

fn parse_switch_condition(channel_id: &str, value: Value) -> anyhow::Result<SwitchCondition> {
    serde_json::from_value(value).map_err(|error| {
        tracing::error!(
            channel_id = %channel_id,
            error = %error,
            "Invalid switch_condition JSON in route_channel_bindings"
        );
        anyhow::anyhow!("invalid switch_condition for channel {channel_id}: {error}")
    })
}

/// 路由全局版本 + 更新时间（用于 lag 指标与 admin status）。
#[derive(Debug, Clone)]
pub struct RouteVersionInfo {
    pub version: i64,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn check_route_version_info(pool: &PgPool) -> Result<RouteVersionInfo, sqlx::Error> {
    let row = sqlx::query(
        "SELECT version, updated_at FROM route_sync_metadata WHERE key = 'global_route_version'",
    )
    .fetch_one(pool)
    .await?;
    Ok(RouteVersionInfo {
        version: row.get("version"),
        updated_at: row.get("updated_at"),
    })
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn check_tenants_count(pool: &PgPool) -> Result<i64, sqlx::Error> {
    let row = sqlx::query("SELECT COUNT(*) as count FROM tenants")
        .fetch_one(pool)
        .await?;
    let count: i64 = row.get("count");
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prepare_channel_isolates_invalid_channel_without_failing_others() {
        let good = prepare_channel(
            &json!({"upstream_type": "transparent"}),
            &json!({"egress": {"adapter": "http_json", "base_url": "https://api.example.com", "request": {"method": "POST", "path": "/v1", "body_encoding": "json"}}}),
        );
        match good {
            PreparedChannel::Transparent {
                adapter,
                egress_hash,
                supplier_hash,
                ..
            } => {
                assert_eq!(adapter.as_ref(), "http_json");
                assert!(!egress_hash.is_empty());
                assert!(!supplier_hash.is_empty());
            }
            other => panic!("expected Transparent, got {other:?}"),
        }

        let bad = prepare_channel(
            &json!({"upstream_type": "microservice", "contract_id": "NO_SUCH_CONTRACT"}),
            &json!({}),
        );
        match bad {
            PreparedChannel::Invalid {
                unknown_contract_id,
                mode_hint,
                ..
            } => {
                assert_eq!(unknown_contract_id.as_deref(), Some("NO_SUCH_CONTRACT"));
                assert_eq!(mode_hint.as_ref(), "microservice");
            }
            other => panic!("expected Invalid, got {other:?}"),
        }
    }
}
