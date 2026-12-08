//! Tenant response cache via mazbri-cache-service (H-05 & Step 05 S05-3).
//!
//! Enforces strict tenant namespace isolation, routing header + length-prefixed query + body SHA-256
//! cache keys, and inner HTTP method cacheability rules (wildcard caches `GET`/`HEAD` only;
//! `POST` requires an explicit non-wildcard `api_ttl` endpoint rule).

use super::execution::{ProxyBody, UpstreamResponse, ValidatedJsonStr};
use super::validation::{GatewayRequest, canonical_request_sha256};
use crate::config::ServiceEndpoint;
use crate::crypto::TenantCryptoState;
use crate::tarpc_client::TarpcClientPool;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use mazbri_core::num::SaturatingFrom;
use mazbri_rpc::{CacheGetRequest, CacheSetRequest};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tracing::{Instrument, debug, warn};
use uuid::Uuid;

/// Max body bytes we will put into the tenant response cache.
const MAX_CACHEABLE_BODY_BYTES: usize = 512 * 1024;

/// Short fail-open timeout for cache get RPC when the snapshot says caching is on.
const CACHE_GET_TIMEOUT: Duration = Duration::from_millis(8);

const PUBLIC_CACHE_PARTITION: &str = "__public__";
const RESPONSE_CACHE_SEAL_DOMAIN: &str = "response_cache";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SealedCacheEnvelope {
    sealed: bool,
    key_version: String,
    ciphertext_b64: String,
}

#[derive(Debug, Clone)]
pub struct TenantCachePolicy {
    pub enabled: bool,
    pub tenant_isolated: bool,
    pub api_ttl: Arc<HashMap<String, u64>>,
}

impl Default for TenantCachePolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            tenant_isolated: true,
            api_ttl: Arc::new(HashMap::new()),
        }
    }
}

impl From<mazbri_product::TenantCacheConfigSnapshot> for TenantCachePolicy {
    fn from(snapshot: mazbri_product::TenantCacheConfigSnapshot) -> Self {
        Self {
            enabled: snapshot.enabled,
            tenant_isolated: snapshot.tenant_isolated,
            api_ttl: snapshot.api_ttl,
        }
    }
}

impl TenantCachePolicy {
    /// Returns `true` when `path` matches an explicit non-wildcard `api_ttl` rule (`ttl > 0`).
    #[must_use]
    pub fn has_explicit_api_ttl(&self, path: &str) -> bool {
        if self.api_ttl.get(path).is_some_and(|ttl| *ttl > 0) {
            return true;
        }
        for (pattern, ttl) in self.api_ttl.as_ref() {
            if *ttl == 0 {
                continue;
            }
            if let Some(prefix) = pattern.strip_suffix('*')
                && !prefix.is_empty()
                && prefix != "/"
                && path.starts_with(prefix)
            {
                return true;
            }
        }
        false
    }

    /// Evaluates whether inner `(method, path)` may be served from or stored in the response cache.
    ///
    /// - Without an explicit `api_ttl` rule (wildcard/default cache), ONLY inner `GET` / `HEAD` are cached.
    /// - With an explicit non-wildcard `api_ttl` rule (e.g. `"/dev19-mock": 60`), read-only query `POST`
    ///   is also permitted unless `cacheable_methods` explicitly restricts it.
    #[must_use]
    pub fn is_request_cacheable(&self, method: &str, path: &str) -> bool {
        if !self.enabled {
            return false;
        }
        match method.trim().to_ascii_uppercase().as_str() {
            "GET" | "HEAD" => true,
            "POST" => self.has_explicit_api_ttl(path),
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CachedUpstreamResponse {
    pub status: u16,
    pub error: String,
    pub content_type: Option<String>,
    pub body: CachedBody,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data")]
pub(crate) enum CachedBody {
    Empty,
    Json(serde_json::Value),
    JsonRaw(String),
    Text(String),
    Binary(String),
}

impl CachedUpstreamResponse {
    pub(crate) fn from_upstream(response: &UpstreamResponse) -> Option<Self> {
        if response.status < 200 || response.status >= 300 || !response.error.is_empty() {
            return None;
        }
        if usize::saturating_from(response.body_bytes_len) > MAX_CACHEABLE_BODY_BYTES {
            return None;
        }
        let body = match &response.body {
            ProxyBody::Empty => CachedBody::Empty,
            ProxyBody::JsonValue(v) => CachedBody::Json(v.clone()),
            ProxyBody::ValidatedJsonRawStr(validated) => {
                let s = validated.as_str();
                if s.len() > MAX_CACHEABLE_BODY_BYTES || s.trim_ascii().is_empty() {
                    return None;
                }
                CachedBody::JsonRaw(s.to_string())
            }
            ProxyBody::JsonRawStr(raw) => {
                if raw.len() > MAX_CACHEABLE_BODY_BYTES
                    || serde_json::from_str::<&RawValue>(raw).is_err()
                {
                    return None;
                }
                CachedBody::JsonRaw(raw.to_string())
            }
            ProxyBody::JsonRaw(bytes) => {
                if bytes.len() > MAX_CACHEABLE_BODY_BYTES {
                    return None;
                }
                let s = std::str::from_utf8(bytes).ok()?;
                serde_json::from_str::<&RawValue>(s).ok()?;
                CachedBody::JsonRaw(s.to_string())
            }
            ProxyBody::Text(s) => {
                if s.len() > MAX_CACHEABLE_BODY_BYTES {
                    return None;
                }
                CachedBody::Text(s.clone())
            }
            ProxyBody::Binary(bytes) => {
                if bytes.len() > MAX_CACHEABLE_BODY_BYTES {
                    return None;
                }
                CachedBody::Binary(STANDARD.encode(bytes))
            }
        };
        Some(Self {
            status: response.status,
            error: response.error.clone(),
            content_type: response.content_type.clone(),
            body,
        })
    }

    pub(crate) fn into_upstream(self, verified_integrity: bool) -> UpstreamResponse {
        let (body, body_bytes_len) = match self.body {
            CachedBody::Empty => (ProxyBody::Empty, 0),
            CachedBody::Json(v) => {
                let raw = serde_json::to_string(&v).unwrap_or_else(|_| "null".into());
                let len = raw.len() as u64;
                let body = ValidatedJsonStr::from_trusted(raw.as_str()).map_or_else(
                    || ProxyBody::JsonRawStr(Arc::from(raw)),
                    ProxyBody::ValidatedJsonRawStr,
                );
                (body, len)
            }
            CachedBody::JsonRaw(raw) => {
                let len = raw.len() as u64;
                let body = if verified_integrity
                    && let Some(validated) = ValidatedJsonStr::from_trusted(raw.as_str())
                {
                    ProxyBody::ValidatedJsonRawStr(validated)
                } else {
                    ProxyBody::JsonRawStr(Arc::from(raw))
                };
                (body, len)
            }
            CachedBody::Text(s) => {
                let len = s.len() as u64;
                (ProxyBody::Text(s), len)
            }
            CachedBody::Binary(encoded) => match STANDARD.decode(encoded) {
                Ok(bytes) => {
                    let len = bytes.len() as u64;
                    (ProxyBody::Binary(bytes), len)
                }
                Err(_) => (ProxyBody::Empty, 0),
            },
        };
        UpstreamResponse {
            status: self.status,
            body,
            error: self.error,
            content_type: self.content_type,
            body_bytes_len,
            upstream_wire_duration: Duration::ZERO,
            upstream_request_id: String::new(),
        }
    }
}

/// Builds a tenant-isolated (or `__public__` when explicitly shared without route override and plaintext)
/// proxy response cache key incorporating routing headers, length-prefixed query params, and canonical body SHA-256.
#[must_use]
pub(crate) fn build_proxy_cache_key(
    tenant_id: &str,
    req: &GatewayRequest,
    tenant_isolated: bool,
    has_tenant_route_override: bool,
    is_encrypted_tenant: bool,
) -> String {
    let partition = if tenant_isolated || has_tenant_route_override || is_encrypted_tenant {
        tenant_id
    } else {
        PUBLIC_CACHE_PARTITION
    };
    format!(
        "proxy:{}",
        canonical_request_sha256(req, Some(partition), true)
    )
}

/// Returns true when the gateway policy confirms this request is eligible for cache RPC.
#[must_use]
pub(crate) fn should_attempt_cache_rpc(cache_enabled: bool) -> bool {
    cache_enabled
}

pub(crate) struct CacheLookupArgs<'a> {
    pub(crate) pool: &'a TarpcClientPool,
    pub(crate) endpoint: &'a ServiceEndpoint,
    pub(crate) crypto_state: &'a TenantCryptoState,
    pub(crate) tenant_uuid: Uuid,
    pub(crate) tenant_id: &'a str,
    pub(crate) encryption_mode: &'a str,
    pub(crate) cache_key: &'a str,
    pub(crate) cache_enabled: bool,
}

pub(crate) async fn try_get_cached_response(
    args: CacheLookupArgs<'_>,
) -> Option<CachedUpstreamResponse> {
    if !should_attempt_cache_rpc(args.cache_enabled) {
        return None;
    }
    let span = tracing::info_span!(
        "response_cache.get",
        tenant_id = %args.tenant_id,
        cache_key = %args.cache_key,
    );
    let started = std::time::Instant::now();
    let Some(client) = args.pool.try_get_ready_cache_client(args.endpoint.url()) else {
        debug!("Proxy response cache get: client not ready (non-blocking fail-open)");
        return None;
    };
    let rpc_ctx = TarpcClientPool::rpc_context(CACHE_GET_TIMEOUT);
    let get_fut = client.get(
        rpc_ctx,
        CacheGetRequest {
            tenant_id: args.tenant_id.to_string(),
            key: args.cache_key.to_string(),
        },
    );
    let response = match tokio::time::timeout(CACHE_GET_TIMEOUT, get_fut)
        .instrument(span)
        .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            debug!(error = %e, "Proxy response cache get: RPC failed (fail-open)");
            return None;
        }
        Err(_) => {
            debug!(
                timeout_ms = CACHE_GET_TIMEOUT.as_millis(),
                "Proxy response cache get: timed out (fail-open)"
            );
            return None;
        }
    };
    if let Some(err) = response.error {
        debug!(error = %err.message(), "Proxy response cache get: service error (fail-open)");
        return None;
    }
    if !response.found || response.value.is_empty() {
        return None;
    }
    let cached = decode_cached_response(
        args.crypto_state,
        args.tenant_uuid,
        args.encryption_mode,
        args.cache_key,
        &response.value,
    )
    .await;
    debug!(
        cache_lookup_ms = started.elapsed().as_millis(),
        hit = cached.is_some(),
        "response cache get finished"
    );
    cached
}

pub(crate) struct CacheStoreArgs<'a> {
    pub(crate) pool: &'a TarpcClientPool,
    pub(crate) endpoint: &'a ServiceEndpoint,
    pub(crate) crypto_state: &'a TenantCryptoState,
    pub(crate) tenant_uuid: Uuid,
    pub(crate) tenant_id: &'a str,
    pub(crate) encryption_mode: &'a str,
    pub(crate) cache_key: &'a str,
    pub(crate) response: &'a UpstreamResponse,
    pub(crate) path: &'a str,
    pub(crate) cache_enabled: bool,
}

pub(crate) async fn try_put_cached_response(args: CacheStoreArgs<'_>) {
    if !should_attempt_cache_rpc(args.cache_enabled) {
        return;
    }
    let Some(payload) = CachedUpstreamResponse::from_upstream(args.response) else {
        return;
    };
    let Some(value) = encode_cached_response(
        args.crypto_state,
        args.tenant_uuid,
        args.encryption_mode,
        args.cache_key,
        &payload,
    )
    .await
    else {
        return;
    };
    let Some(client) = args.pool.try_get_ready_cache_client(args.endpoint.url()) else {
        debug!("Proxy response cache set: client not ready (non-blocking fail-open)");
        return;
    };
    let rpc_ctx = TarpcClientPool::rpc_context(args.endpoint.timeout());
    match client
        .set(
            rpc_ctx,
            CacheSetRequest {
                tenant_id: args.tenant_id.to_string(),
                key: args.cache_key.to_string(),
                value,
                ttl_seconds: 0,
                endpoint: args.path.to_string(),
            },
        )
        .await
    {
        Ok(r) if r.error.is_some() => {
            let msg = r
                .error
                .as_ref()
                .map_or_default(mazbri_rpc::RpcError::message);
            debug!(error = %msg, path = %args.path, "Proxy response cache set: service error (fail-open)");
        }
        Ok(_) => {
            debug!(tenant_id = %args.tenant_id, key = %args.cache_key, path = %args.path, "Proxy response cached");
        }
        Err(e) => {
            debug!(error = %e, path = %args.path, "Proxy response cache set: RPC failed (fail-open)");
        }
    }
}

async fn encode_cached_response(
    crypto_state: &TenantCryptoState,
    tenant_uuid: Uuid,
    encryption_mode: &str,
    cache_key: &str,
    payload: &CachedUpstreamResponse,
) -> Option<Vec<u8>> {
    let plain = match serde_json::to_vec(payload) {
        Ok(v) => v,
        Err(e) => {
            debug!(error = %e, "Proxy response cache set: encode failed");
            return None;
        }
    };
    if encryption_mode == "none" {
        return Some(plain);
    }
    let (key_version, ciphertext) = match crypto_state
        .seal_shared_store(RESPONSE_CACHE_SEAL_DOMAIN, tenant_uuid, cache_key, &plain)
        .await
    {
        Ok(pair) => pair,
        Err(e) => {
            warn!(error = %e, tenant_id = %tenant_uuid, "Proxy response cache set: seal failed; skipping cache write");
            return None;
        }
    };
    let envelope = SealedCacheEnvelope {
        sealed: true,
        key_version,
        ciphertext_b64: STANDARD.encode(ciphertext),
    };
    serde_json::to_vec(&envelope).ok()
}

async fn decode_cached_response(
    crypto_state: &TenantCryptoState,
    tenant_uuid: Uuid,
    encryption_mode: &str,
    cache_key: &str,
    raw: &[u8],
) -> Option<CachedUpstreamResponse> {
    if encryption_mode == "none" {
        return match serde_json::from_slice::<CachedUpstreamResponse>(raw) {
            Ok(cached) => Some(cached),
            Err(e) => {
                warn!(error = %e, "Proxy response cache get: decode failed");
                None
            }
        };
    }
    let envelope = match serde_json::from_slice::<SealedCacheEnvelope>(raw) {
        Ok(env) if env.sealed => env,
        Ok(_) => {
            warn!(tenant_id = %tenant_uuid, "Proxy response cache get: rejected unsealed entry for encrypted tenant");
            return None;
        }
        Err(e) => {
            warn!(error = %e, tenant_id = %tenant_uuid, "Proxy response cache get: sealed envelope decode failed");
            return None;
        }
    };
    let ciphertext = match STANDARD.decode(&envelope.ciphertext_b64) {
        Ok(bytes) => bytes,
        Err(e) => {
            warn!(error = %e, tenant_id = %tenant_uuid, "Proxy response cache get: sealed base64 decode failed");
            return None;
        }
    };
    let plain = match crypto_state
        .open_shared_store(
            &envelope.key_version,
            RESPONSE_CACHE_SEAL_DOMAIN,
            tenant_uuid,
            cache_key,
            &ciphertext,
        )
        .await
    {
        Ok(bytes) => bytes,
        Err(e) => {
            warn!(error = %e, tenant_id = %tenant_uuid, "Proxy response cache get: unseal failed");
            return None;
        }
    };
    match serde_json::from_slice::<CachedUpstreamResponse>(&plain) {
        Ok(cached) => Some(cached),
        Err(e) => {
            warn!(error = %e, "Proxy response cache get: plaintext decode failed");
            None
        }
    }
}

#[cfg(test)]
mod skip_disabled_cache_tests {
    use super::{
        GatewayRequest, TenantCachePolicy, build_proxy_cache_key, should_attempt_cache_rpc,
    };
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[test]
    fn disabled_snapshot_skips_cache_rpc() {
        assert!(
            !should_attempt_cache_rpc(false),
            "false / missing cache_configs must skip RPC"
        );
        assert!(
            should_attempt_cache_rpc(true),
            "enabled cache_configs must allow RPC"
        );
    }

    #[test]
    fn cache_key_isolates_tenants_headers_and_query_boundaries() {
        let req_v1: GatewayRequest = serde_json::from_str(
            r#"{"product_id":"8000000001","path":"/v1/q","method":"GET","headers":{"X-Api-Version":"v1"},"query":{"a":"1&b=2"}}"#,
        )
        .unwrap();
        let req_v2: GatewayRequest = serde_json::from_str(
            r#"{"product_id":"8000000001","path":"/v1/q","method":"GET","headers":{"x-api-version":"v2"},"query":{"a":"1&b=2"}}"#,
        )
        .unwrap();
        let req_split_query: GatewayRequest = serde_json::from_str(
            r#"{"product_id":"8000000001","path":"/v1/q","method":"GET","headers":{"X-Api-Version":"v1"},"query":{"a":"1","b":"2"}}"#,
        )
        .unwrap();

        assert_ne!(
            build_proxy_cache_key("tenant-a", &req_v1, true, false, false),
            build_proxy_cache_key("tenant-b", &req_v1, true, false, false)
        );
        // Shared mode still isolates when tenant has a dedicated route override.
        assert_ne!(
            build_proxy_cache_key("tenant-a", &req_v1, false, true, false),
            build_proxy_cache_key("tenant-b", &req_v1, false, false, false)
        );
        // Encrypted tenants are ALWAYS isolated even when tenant_isolated=false and no route override.
        assert_ne!(
            build_proxy_cache_key("tenant-a", &req_v1, false, false, true),
            build_proxy_cache_key("tenant-b", &req_v1, false, false, true)
        );
        assert_ne!(
            build_proxy_cache_key("tenant-a", &req_v1, false, false, true),
            build_proxy_cache_key("tenant-a", &req_v1, false, false, false)
        );
        assert_ne!(
            build_proxy_cache_key("tenant-a", &req_v1, true, false, false),
            build_proxy_cache_key("tenant-a", &req_v2, true, false, false)
        );
        assert_ne!(
            build_proxy_cache_key("tenant-a", &req_v1, true, false, false),
            build_proxy_cache_key("tenant-a", &req_split_query, true, false, false)
        );
    }

    #[tokio::test]
    async fn encrypted_tenant_response_cache_seals_payload_and_rejects_plaintext() {
        let redis = crate::redis_client::RedisClient::unconnected("redis://127.0.0.1:1").unwrap();
        let kr = mazbri_core::crypto::supplier_secrets::RootMaterialKeyring::from_raw_keys(
            Some("v1".into()),
            true,
            [("v1".into(), [0x33u8; 32])],
        )
        .unwrap();
        let crypto_state = crate::crypto::TenantCryptoState::for_test_with_keyring(redis, kr);
        let tenant_a = uuid::Uuid::new_v4();
        let tenant_b = uuid::Uuid::new_v4();
        let payload = super::CachedUpstreamResponse {
            status: 200,
            error: String::new(),
            content_type: Some("application/json".into()),
            body: super::CachedBody::Json(serde_json::json!({"pii":"secret-value-99"})),
        };
        let encoded =
            super::encode_cached_response(&crypto_state, tenant_a, "full", "k1", &payload)
                .await
                .expect("sealed bytes");
        assert!(
            !String::from_utf8_lossy(&encoded).contains("secret-value-99"),
            "sealed response cache entry must not contain plaintext"
        );
        let decoded =
            super::decode_cached_response(&crypto_state, tenant_a, "full", "k1", &encoded)
                .await
                .expect("unseal for owner");
        assert_eq!(decoded.status, 200);
        assert!(
            super::decode_cached_response(&crypto_state, tenant_b, "full", "k1", &encoded)
                .await
                .is_none(),
            "cross-tenant unseal must fail"
        );
        let plain_bytes = serde_json::to_vec(&payload).unwrap();
        assert!(
            super::decode_cached_response(&crypto_state, tenant_a, "full", "k1", &plain_bytes)
                .await
                .is_none(),
            "encrypted tenant must reject unsealed plaintext cache entries"
        );
    }

    #[test]
    fn wildcard_policy_caches_only_get_head_while_explicit_api_ttl_allows_post() {
        let wildcard = TenantCachePolicy {
            enabled: true,
            tenant_isolated: true,
            api_ttl: Arc::new(HashMap::from([("/*".to_string(), 60)])),
        };
        assert!(wildcard.is_request_cacheable("GET", "/v1/items"));
        assert!(wildcard.is_request_cacheable("HEAD", "/v1/items"));
        assert!(!wildcard.is_request_cacheable("POST", "/v1/items"));
        assert!(!wildcard.is_request_cacheable("DELETE", "/v1/items"));

        let explicit = TenantCachePolicy {
            enabled: true,
            tenant_isolated: true,
            api_ttl: Arc::new(HashMap::from([("/dev19-mock".to_string(), 60)])),
        };
        assert!(explicit.is_request_cacheable("POST", "/dev19-mock"));
        assert!(!explicit.is_request_cacheable("POST", "/v1/orders"));
        assert!(!explicit.is_request_cacheable("DELETE", "/dev19-mock"));
    }

    #[tokio::test]
    async fn cache_get_timeout_fail_opens_within_budget() {
        let started = Instant::now();
        let hanging = async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            "never"
        };
        let result = tokio::time::timeout(super::CACHE_GET_TIMEOUT, hanging).await;
        assert!(result.is_err(), "hanging get must time out");
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "fail-open timeout must stay near {} ms, elapsed={:?}",
            super::CACHE_GET_TIMEOUT.as_millis(),
            started.elapsed()
        );
    }

    #[test]
    fn t5_3_response_cache_trust_boundary_for_plaintext_vs_aead() {
        let tampered = super::CachedUpstreamResponse {
            status: 200,
            error: String::new(),
            content_type: Some("application/json".to_string()),
            body: super::CachedBody::JsonRaw("bad{json".to_string()),
        };
        let plain_upstream = tampered.clone().into_upstream(false);
        assert!(
            matches!(plain_upstream.body, super::ProxyBody::JsonRawStr(_)),
            "unverified plaintext cache hit must stay on JsonRawStr"
        );
        let serialized = crate::gateway::serializer::serialize_proxy_response(
            plain_upstream.status,
            "req-tampered",
            &plain_upstream.body,
            None,
            plain_upstream.content_type.as_deref(),
        )
        .expect("serialize fallback");
        let v: serde_json::Value =
            serde_json::from_slice(&serialized.bytes).expect("valid fallback envelope");
        assert_eq!(v["data"]["body_encoding"], "json_raw_invalid");

        let valid_cached = super::CachedUpstreamResponse {
            status: 200,
            error: String::new(),
            content_type: Some("application/json".to_string()),
            body: super::CachedBody::JsonRaw(r#"{"ok":1}"#.to_string()),
        };
        let sealed_upstream = valid_cached.into_upstream(true);
        assert!(
            matches!(
                sealed_upstream.body,
                super::ProxyBody::ValidatedJsonRawStr(_)
            ),
            "AEAD-verified encrypted cache hit must upgrade to ValidatedJsonRawStr"
        );
    }
}
