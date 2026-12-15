use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

mod serde_arc_str {
    use serde::de::{self, Visitor};
    use serde::{Deserializer, Serializer};
    use std::fmt;
    use std::sync::Arc;

    pub fn serialize<S: Serializer>(val: &Arc<str>, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(val)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Arc<str>, D::Error> {
        struct ArcStrVisitor;
        impl Visitor<'_> for ArcStrVisitor {
            type Value = Arc<str>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(Arc::from(v))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(Arc::from(v))
            }
        }
        deserializer.deserialize_str(ArcStrVisitor)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteMatchContext {
    #[serde(with = "serde_arc_str")]
    pub tenant_id: Arc<str>,
    #[serde(with = "serde_arc_str")]
    pub product_id: Arc<str>,
    pub client_version: Option<String>,
    /// Explicitly opt into deterministic per-tenant sticky channel selection (SHA-256).
    /// Defaults to `false` (per-request full-resolution `u64` weighted sampling).
    #[serde(default)]
    pub sticky_tenant: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwitchCondition {
    pub max_retries: u32,
    pub timeout_ms: u64,
    #[serde(default = "default_true")]
    pub switch_on_timeout: bool,
    #[serde(default = "default_true")]
    pub switch_on_bad_gateway: bool,
    #[serde(default)]
    pub switch_on_internal_error: bool,
    #[serde(default)]
    pub switch_on_status_codes: Vec<u16>,
}

impl Default for SwitchCondition {
    fn default() -> Self {
        Self {
            max_retries: 0,
            timeout_ms: 0,
            switch_on_timeout: true,
            switch_on_bad_gateway: true,
            switch_on_internal_error: false,
            switch_on_status_codes: Vec::new(),
        }
    }
}

const fn default_true() -> bool {
    true
}

/// 通道级跨租户总限流覆盖模式（未声明时回退至网关全局默认值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteRateLimitMode {
    Reject,
    Queue,
}

impl RouteRateLimitMode {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.eq_ignore_ascii_case("reject") {
            Some(Self::Reject)
        } else if raw.eq_ignore_ascii_case("queue") {
            Some(Self::Queue)
        } else {
            None
        }
    }
}

/// 从 `channels.config` 预提取的轻量 `Copy` 限流参数覆盖项。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelRateLimitOverrides {
    pub mode: Option<RouteRateLimitMode>,
    pub max_wait_ms: Option<u64>,
    pub max_queue_depth: Option<u64>,
}

impl ChannelRateLimitOverrides {
    #[must_use]
    pub fn from_channel_config(channel_config: &serde_json::Value) -> Self {
        Self {
            mode: channel_config
                .get("rate_limit_mode")
                .and_then(serde_json::Value::as_str)
                .and_then(RouteRateLimitMode::parse),
            max_wait_ms: channel_config
                .get("rate_limit_max_wait_ms")
                .and_then(serde_json::Value::as_u64)
                .filter(|v| *v > 0),
            max_queue_depth: channel_config
                .get("rate_limit_max_queue_depth")
                .and_then(serde_json::Value::as_u64)
                .filter(|v| *v > 0),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateChannel<P = ()> {
    #[serde(with = "serde_arc_str")]
    pub channel_id: Arc<str>,
    #[serde(with = "serde_arc_str")]
    pub channel_code: Arc<str>,
    pub channel_name: String,
    #[serde(with = "serde_arc_str")]
    pub supplier_id: Arc<str>,
    #[serde(with = "serde_arc_str")]
    pub supplier_code: Arc<str>,
    pub supplier_name: String,
    #[serde(with = "serde_arc_str")]
    pub supplier_upstream_url: Arc<str>,
    #[serde(with = "serde_arc_str")]
    pub path_prefix: Arc<str>,
    pub switch_condition: SwitchCondition,
    pub order: u32,
    pub version_tag: Option<String>,
    pub weight: Option<u32>,
    /// Cross-tenant total QPS for this channel (`channels.qps_limit`).
    /// `0` means unlimited. Enforced by gateway independently of tenant ratelimit.
    #[serde(default)]
    pub qps_limit: i32,
    /// Upstream cost price per call (`channels.cost_price`, decimal string).
    #[serde(with = "serde_arc_str")]
    pub cost_price: Arc<str>,
    /// Pre-parsed channel rate-limit overrides (`Copy`).
    #[serde(default)]
    pub rate_limit: ChannelRateLimitOverrides,
    /// Optional pre-parsed runtime payload populated at route load time.
    #[serde(skip, default)]
    pub prepared: P,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RouteKey {
    tenant_id: Option<Arc<str>>,
    product_id: Arc<str>,
}

impl RouteKey {
    pub fn product_default(product_id: impl Into<Arc<str>>) -> Self {
        Self {
            tenant_id: None,
            product_id: product_id.into(),
        }
    }
    pub fn tenant_product(tenant_id: impl Into<Arc<str>>, product_id: impl Into<Arc<str>>) -> Self {
        Self {
            tenant_id: Some(tenant_id.into()),
            product_id: product_id.into(),
        }
    }
}

#[derive(Clone)]
pub struct RouteEngine<P = ()> {
    routes: HashMap<RouteKey, Arc<[Arc<CandidateChannel<P>>]>>,
}

impl<P> RouteEngine<P> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            routes: HashMap::new(),
        }
    }

    #[must_use]
    pub fn with_routes(routes: HashMap<String, Vec<CandidateChannel<P>>>) -> Self {
        let routes = routes
            .into_iter()
            .map(|(product_id, channels)| {
                (
                    RouteKey::product_default(product_id),
                    freeze_sorted_channels(channels),
                )
            })
            .collect();
        Self { routes }
    }

    #[must_use]
    pub fn with_scoped_routes(routes: HashMap<RouteKey, Vec<CandidateChannel<P>>>) -> Self {
        let routes = routes
            .into_iter()
            .map(|(key, channels)| (key, freeze_sorted_channels(channels)))
            .collect();
        Self { routes }
    }

    #[must_use]
    pub fn route_count(&self) -> usize {
        self.routes.len()
    }

    #[must_use]
    pub fn unique_service_urls(&self) -> Vec<String> {
        self.unique_service_urls_where(|_| true)
    }

    /// Distinct supplier upstream URLs of channels accepted by `keep`.
    #[must_use]
    pub fn unique_service_urls_where(
        &self,
        keep: impl Fn(&CandidateChannel<P>) -> bool,
    ) -> Vec<String> {
        let mut urls = HashSet::new();
        for channels in self.routes.values() {
            for channel in channels.iter().filter(|c| keep(c)) {
                urls.insert(channel.supplier_upstream_url.to_string());
            }
        }
        urls.into_iter().collect()
    }

    /// Read-only iteration over all candidate channels across all routes.
    pub fn for_each_candidate_channel(&self, mut visit: impl FnMut(&CandidateChannel<P>)) {
        for channels in self.routes.values() {
            for channel in channels.iter() {
                visit(channel);
            }
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    #[must_use]
    pub fn match_route(
        &self,
        ctx: &RouteMatchContext,
    ) -> Option<Cow<'_, [Arc<CandidateChannel<P>>]>> {
        let tenant_route =
            RouteKey::tenant_product(Arc::clone(&ctx.tenant_id), Arc::clone(&ctx.product_id));
        let default_route = RouteKey::product_default(Arc::clone(&ctx.product_id));
        let base = self
            .routes
            .get(&tenant_route)
            .or_else(|| self.routes.get(&default_route))?;

        let mut channels: Cow<'_, [Arc<CandidateChannel<P>>]> = Cow::Borrowed(base.as_ref());

        if let Some(ref cv) = ctx.client_version {
            let filtered: Vec<Arc<CandidateChannel<P>>> = channels
                .iter()
                .filter(|c| c.version_tag.as_deref() == Some(cv.as_str()))
                .cloned()
                .collect();
            if !filtered.is_empty() {
                channels = Cow::Owned(filtered);
            }
        }

        let total_weight: u64 = channels
            .iter()
            .map(|c| u64::from(c.weight.unwrap_or(0)))
            .sum();
        if total_weight > 0
            && let Some(idx) =
                select_weighted_index(&channels, &ctx.tenant_id, ctx.sticky_tenant, total_weight)
            && idx > 0
        {
            let vec = channels.to_mut();
            let selected = vec.remove(idx);
            vec.insert(0, selected);
        }

        Some(channels)
    }
}

impl<P> Default for RouteEngine<P> {
    fn default() -> Self {
        Self::new()
    }
}

fn freeze_sorted_channels<P>(
    mut channels: Vec<CandidateChannel<P>>,
) -> Arc<[Arc<CandidateChannel<P>>]> {
    channels.sort_by_key(|c| c.order);
    let boxed: Vec<Arc<CandidateChannel<P>>> = channels.into_iter().map(Arc::new).collect();
    Arc::from(boxed)
}

fn select_weighted_index<P>(
    channels: &[Arc<CandidateChannel<P>>],
    tenant_id: &str,
    sticky_tenant: bool,
    total_weight: u64,
) -> Option<usize> {
    if total_weight == 0 {
        return None;
    }
    let roll = if sticky_tenant && !tenant_id.is_empty() {
        let digest = Sha256::digest(tenant_id.as_bytes());
        let prefix = u64::from_be_bytes([
            digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
        ]);
        prefix % total_weight
    } else {
        rand::random_range(0..total_weight)
    };
    let mut cumulative: u64 = 0;
    for (idx, channel) in channels.iter().enumerate() {
        let w = u64::from(channel.weight.unwrap_or(0));
        if w > 0 {
            cumulative += w;
            if roll < cumulative {
                return Some(idx);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_channel(
        id: &str,
        order: u32,
        weight: Option<u32>,
        version_tag: Option<&str>,
    ) -> CandidateChannel<u32> {
        CandidateChannel {
            channel_id: id.into(),
            channel_code: id.into(),
            channel_name: id.into(),
            supplier_id: "s".into(),
            supplier_code: "sc".into(),
            supplier_name: "sn".into(),
            supplier_upstream_url: "http://127.0.0.1:8080".into(),
            path_prefix: "/".into(),
            switch_condition: SwitchCondition::default(),
            order,
            version_tag: version_tag.map(str::to_string),
            weight,
            qps_limit: 0,
            cost_price: "0".into(),
            rate_limit: ChannelRateLimitOverrides::default(),
            prepared: order,
        }
    }

    #[test]
    fn unweighted_match_presorts_by_order_and_borrows_zero_alloc() {
        let mut map = HashMap::new();
        map.insert(
            "p1".to_string(),
            vec![
                sample_channel("c2", 20, None, None),
                sample_channel("c1", 10, None, None),
            ],
        );
        let engine = RouteEngine::with_routes(map);
        let matched = engine
            .match_route(&RouteMatchContext {
                tenant_id: "t1".into(),
                product_id: "p1".into(),
                client_version: None,
                sticky_tenant: false,
            })
            .expect("matched");
        assert!(matches!(matched, Cow::Borrowed(_)));
        assert_eq!(matched[0].channel_id.as_ref(), "c1");
        assert_eq!(matched[1].channel_id.as_ref(), "c2");
        assert_eq!(matched[0].prepared, 10);
    }

    #[test]
    fn version_filter_preserves_order_and_falls_back_when_unmatched() {
        let mut map = HashMap::new();
        map.insert(
            "p1".to_string(),
            vec![
                sample_channel("v2-b", 2, None, Some("v2")),
                sample_channel("v1-a", 1, None, Some("v1")),
                sample_channel("v2-a", 0, None, Some("v2")),
            ],
        );
        let engine = RouteEngine::with_routes(map);
        let v2 = engine
            .match_route(&RouteMatchContext {
                tenant_id: "t1".into(),
                product_id: "p1".into(),
                client_version: Some("v2".into()),
                sticky_tenant: false,
            })
            .expect("v2");
        assert_eq!(v2.len(), 2);
        assert_eq!(v2[0].channel_id.as_ref(), "v2-a");
        assert_eq!(v2[1].channel_id.as_ref(), "v2-b");

        let fallback = engine
            .match_route(&RouteMatchContext {
                tenant_id: "t1".into(),
                product_id: "p1".into(),
                client_version: Some("v999".into()),
                sticky_tenant: false,
            })
            .expect("fallback");
        assert!(matches!(fallback, Cow::Borrowed(_)));
        assert_eq!(fallback.len(), 3);
    }

    #[test]
    fn rate_limit_overrides_parse_cleanly() {
        let cfg = serde_json::json!({
            "rate_limit_mode": "queue",
            "rate_limit_max_wait_ms": 1500,
            "rate_limit_max_queue_depth": 32
        });
        let parsed = ChannelRateLimitOverrides::from_channel_config(&cfg);
        assert_eq!(parsed.mode, Some(RouteRateLimitMode::Queue));
        assert_eq!(parsed.max_wait_ms, Some(1500));
        assert_eq!(parsed.max_queue_depth, Some(32));
    }

    #[test]
    fn weighted_sampling_hits_sub_one_percent_tail_and_handles_u32_max_weights() {
        let mut map = HashMap::new();
        map.insert(
            "p_tail".to_string(),
            vec![
                sample_channel("heavy", 1, Some(999), None),
                sample_channel("tail", 2, Some(1), None),
            ],
        );
        map.insert(
            "p_huge".to_string(),
            vec![
                sample_channel("big_a", 1, Some(u32::MAX), None),
                sample_channel("big_b", 2, Some(u32::MAX), None),
            ],
        );
        let engine = RouteEngine::with_routes(map);

        let ctx_tail = RouteMatchContext {
            tenant_id: "single-tenant".into(),
            product_id: "p_tail".into(),
            client_version: None,
            sticky_tenant: false,
        };
        let mut tail_hits = 0usize;
        for _ in 0..20_000 {
            let matched = engine.match_route(&ctx_tail).expect("matched");
            if matched[0].channel_id.as_ref() == "tail" {
                tail_hits += 1;
            }
        }
        assert!(
            tail_hits > 0,
            "sub-1% tail channel (weight 1/1000) must be reachable under u64 sampling"
        );

        let ctx_huge = RouteMatchContext {
            tenant_id: "single-tenant".into(),
            product_id: "p_huge".into(),
            client_version: None,
            sticky_tenant: false,
        };
        let mut seen_a = false;
        let mut seen_b = false;
        for _ in 0..200 {
            let matched = engine.match_route(&ctx_huge).expect("huge matched");
            if matched[0].channel_id.as_ref() == "big_a" {
                seen_a = true;
            } else if matched[0].channel_id.as_ref() == "big_b" {
                seen_b = true;
            }
        }
        assert!(
            seen_a && seen_b,
            "u32::MAX weighted channels must not overflow and must distribute a single tenant"
        );
    }

    #[test]
    fn sticky_tenant_uses_deterministic_sha256_selection() {
        let mut map = HashMap::new();
        map.insert(
            "p_sticky".to_string(),
            vec![
                sample_channel("c1", 1, Some(50), None),
                sample_channel("c2", 2, Some(50), None),
            ],
        );
        let engine = RouteEngine::with_routes(map);
        let ctx = RouteMatchContext {
            tenant_id: "tenant-sticky-42".into(),
            product_id: "p_sticky".into(),
            client_version: None,
            sticky_tenant: true,
        };
        let first = engine.match_route(&ctx).expect("first")[0]
            .channel_id
            .clone();
        for _ in 0..50 {
            let next = engine.match_route(&ctx).expect("next")[0]
                .channel_id
                .clone();
            assert_eq!(
                first, next,
                "sticky tenant must consistently pick the same channel"
            );
        }
    }
}
