use super::{
    Deserialize, Digest, Duration, FallbackRequest, FallbackSnapshot, GatewayRequest,
    GatewayRequestBody, Instant, MazbriClaims, ObservationRequest, ProxyBody, ProxyState, RngExt,
    RuntimeDecision, RuntimeDecisionRequest, Serialize, UpstreamResponse, Uuid, debug, info, warn,
};
use crate::gateway::validation::canonical_request_sha256;
use base64::{Engine as _, engine::general_purpose::STANDARD};

const CBPRO_FALLBACK_SEAL_DOMAIN: &str = "cbpro_fallback";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SealedFallbackEnvelope {
    sealed: bool,
    key_version: String,
    ciphertext_b64: String,
}

/// 熔断降级快照方法门禁：
/// 拒绝携带非空幂等 `req.fingerprint` 的写请求以及 `PUT`/`DELETE`/`PATCH` 请求；
/// 保留 `GET`、`HEAD` 及显式开启 `cb_pro_fallback = true` 且无幂等指纹的只读查询 `POST` 产品。
#[must_use]
pub(super) fn is_cbpro_fallback_eligible(req: &GatewayRequest) -> bool {
    if req
        .fingerprint
        .as_deref()
        .is_some_and(|fp| !fp.trim().is_empty())
    {
        return false;
    }
    matches!(
        req.method.trim().to_ascii_uppercase().as_str(),
        "GET" | "HEAD" | "POST"
    )
}

pub(super) async fn seal_fallback_snapshot_value(
    state: &ProxyState,
    tenant_id: &str,
    cache_key: &str,
    snapshot: &FallbackSnapshot,
    is_encrypted_tenant: bool,
) -> Option<serde_json::Value> {
    if !is_encrypted_tenant {
        return serde_json::to_value(snapshot).ok();
    }
    let Ok(tenant_uuid) = Uuid::parse_str(tenant_id) else {
        warn!(tenant_id = %tenant_id, "CBPro fallback store skipped: invalid tenant_id UUID");
        return None;
    };
    let plain = serde_json::to_vec(snapshot).ok()?;
    let (key_version, ciphertext) = match state
        .crypto_state
        .seal_shared_store(CBPRO_FALLBACK_SEAL_DOMAIN, tenant_uuid, cache_key, &plain)
        .await
    {
        Ok(pair) => pair,
        Err(err) => {
            warn!(tenant_id = %tenant_id, error = %err, "CBPro fallback snapshot seal failed; skipping store");
            return None;
        }
    };
    serde_json::to_value(SealedFallbackEnvelope {
        sealed: true,
        key_version,
        ciphertext_b64: STANDARD.encode(ciphertext),
    })
    .ok()
}

async fn decode_fallback_snapshot_value(
    state: &ProxyState,
    tenant_id: &str,
    cache_key: &str,
    data: serde_json::Value,
    is_encrypted_tenant: bool,
) -> Option<FallbackSnapshot> {
    if !is_encrypted_tenant {
        return serde_json::from_value::<FallbackSnapshot>(data).ok();
    }
    let tenant_uuid = Uuid::parse_str(tenant_id).ok()?;
    let envelope = match serde_json::from_value::<SealedFallbackEnvelope>(data) {
        Ok(env) if env.sealed => env,
        Ok(_) => {
            warn!(tenant_id = %tenant_id, "CBPro fallback rejected unsealed snapshot for encrypted tenant");
            return None;
        }
        Err(err) => {
            warn!(tenant_id = %tenant_id, error = %err, "CBPro fallback sealed envelope decode failed");
            return None;
        }
    };
    let ciphertext = STANDARD.decode(&envelope.ciphertext_b64).ok()?;
    let plain = match state
        .crypto_state
        .open_shared_store(
            &envelope.key_version,
            CBPRO_FALLBACK_SEAL_DOMAIN,
            tenant_uuid,
            cache_key,
            &ciphertext,
        )
        .await
    {
        Ok(bytes) => bytes,
        Err(err) => {
            warn!(tenant_id = %tenant_id, error = %err, "CBPro fallback snapshot unseal failed");
            return None;
        }
    };
    serde_json::from_slice::<FallbackSnapshot>(&plain).ok()
}

pub(super) async fn try_cbpro_fallback(
    state: &ProxyState,
    req: &GatewayRequest,
    claims: &MazbriClaims,
    request_id: &str,
    failure_kind: &str,
    is_encrypted_tenant: bool,
) -> Option<UpstreamResponse> {
    if !is_cbpro_fallback_eligible(req) {
        return None;
    }
    let cbpro_client = state.cbpro_client.as_ref()?;
    let cache_key = build_fallback_cache_key(&claims.tenant_id, req);
    let lookup_started_at = Instant::now();
    let fallback = cbpro_client
        .get_fallback(FallbackRequest {
            product_id: req.product_id.to_string(),
            tenant_id: claims.tenant_id.to_string(),
            cache_key: cache_key.clone(),
            path: req.path.clone(),
            body: if is_encrypted_tenant {
                None
            } else {
                request_body_as_json(req.body.as_ref())
            },
        })
        .await;
    if !fallback.available {
        enqueue_cbpro_observation(
            state,
            build_observation_request(ObservationRequestParts {
                event_type: "cbpro_cache_miss",
                request_id,
                tenant_id: &claims.tenant_id,
                product_id: &req.product_id,
                method: &req.method,
                path: &req.path,
                cache_key: Some(cache_key.clone()),
                status: None,
                service_total_ms: None,
                response: None,
            }),
        );
        debug!(
            request_id = % request_id, product_id = % req.product_id, tenant_id = %
            claims.tenant_id, cache_key = % cache_key, failure_kind = failure_kind,
            "CBPro fallback not available"
        );
        return None;
    }
    let raw_data = fallback.data?;
    let snapshot = decode_fallback_snapshot_value(
        state,
        &claims.tenant_id,
        &cache_key,
        raw_data,
        is_encrypted_tenant,
    )
    .await?;
    let runtime_decision = resolve_runtime_decision(state, req, claims, &cache_key).await;
    let simulated_sleep_ms =
        compute_simulated_sleep_ms(&runtime_decision, lookup_started_at.elapsed());
    if simulated_sleep_ms > 0 {
        tokio::time::sleep(Duration::from_millis(simulated_sleep_ms)).await;
    }
    enqueue_cbpro_observation(
        state,
        build_observation_request(ObservationRequestParts {
            event_type: "cbpro_cache_hit",
            request_id,
            tenant_id: &claims.tenant_id,
            product_id: &req.product_id,
            method: &req.method,
            path: &req.path,
            cache_key: Some(cache_key.clone()),
            status: Some(snapshot.status),
            service_total_ms: Some(mazbri_core::num::millis_u64(lookup_started_at.elapsed())),
            response: Some(&snapshot.data),
        }),
    );
    info!(
        request_id = % request_id, product_id = % req.product_id, tenant_id = % claims
        .tenant_id, source = % fallback.source, failure_kind = failure_kind,
        "Served response from CBPro fallback snapshot"
    );
    info!(
        target: mazbri_core::trace_spans::SPAN_EVENT_TARGET,
        failure_kind = failure_kind,
        status = snapshot.status,
        "cbpro.fallback"
    );
    let body_bytes_len = serde_json::to_vec(&snapshot.data).map_or(0, |bytes| bytes.len() as u64);
    Some(UpstreamResponse {
        status: snapshot.status,
        body: ProxyBody::JsonValue(snapshot.data),
        error: String::new(),
        content_type: Some("application/json; charset=utf-8".to_string()),
        body_bytes_len,
        upstream_wire_duration: Duration::ZERO,
        upstream_request_id: String::new(),
    })
}
pub(super) async fn resolve_runtime_decision(
    state: &ProxyState,
    req: &GatewayRequest,
    claims: &MazbriClaims,
    cache_key: &str,
) -> RuntimeDecision {
    let runtime_key = build_runtime_decision_cache_key(req, &claims.tenant_id, cache_key);
    if let Some(decision) = state.cbpro_runtime_decision_cache.get(&runtime_key) {
        return decision.clone();
    }
    if let Some(client) = state.cbpro_ext_client.as_ref() {
        let response = client
            .get_runtime_decision(RuntimeDecisionRequest {
                tenant_id: claims.tenant_id.to_string(),
                product_id: req.product_id.to_string(),
                method: req.method.clone(),
                path: req.path.clone(),
                cache_key: cache_key.to_string(),
                policy_version: None,
            })
            .await;
        if response.available
            && let Some(decision) = response.decision
        {
            state
                .cbpro_runtime_decision_cache
                .insert(runtime_key, decision.clone());
            return decision;
        }
    }
    let decision = default_runtime_decision(req, claims, cache_key);
    state
        .cbpro_runtime_decision_cache
        .insert(runtime_key, decision.clone());
    decision
}
pub(super) fn build_runtime_decision_cache_key(
    req: &GatewayRequest,
    tenant_id: &str,
    cache_key: &str,
) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(tenant_id.as_bytes());
    hasher.update(b"|");
    hasher.update(req.product_id.as_bytes());
    hasher.update(b"|");
    hasher.update(req.method.as_bytes());
    hasher.update(b"|");
    hasher.update(req.path.as_bytes());
    hasher.update(b"|");
    hasher.update(cache_key.as_bytes());
    hex::encode(hasher.finalize())
}
pub(super) fn default_runtime_decision(
    req: &GatewayRequest,
    claims: &MazbriClaims,
    cache_key: &str,
) -> RuntimeDecision {
    let now = chrono::Utc::now().timestamp_millis();
    RuntimeDecision {
        cache_key: cache_key.to_string(),
        tenant_id: claims.tenant_id.to_string(),
        product_id: req.product_id.to_string(),
        method: req.method.clone(),
        path: req.path.clone(),
        mode: "fallback_only".to_string(),
        policy_version: 0,
        latency_baseline_ms: 120,
        latency_p50_ms: 120,
        latency_p75_ms: 132,
        latency_p95_ms: 150,
        jitter_min_ms: 0,
        jitter_max_ms: 20,
        max_simulated_delay_ms: 1_000,
        current_ttl_secs: 300,
        validate_due: false,
        hot_level: 0,
        last_validation_status: None,
        valid_until_unix_ms: now + 3_000,
        generated_at_unix_ms: now,
    }
}
pub(super) struct ObservationRequestParts<'a> {
    pub(crate) event_type: &'a str,
    pub(crate) request_id: &'a str,
    pub(crate) tenant_id: &'a str,
    pub(crate) product_id: &'a str,
    pub(crate) method: &'a str,
    pub(crate) path: &'a str,
    pub(crate) cache_key: Option<String>,
    pub(crate) status: Option<u16>,
    pub(crate) service_total_ms: Option<u64>,
    pub(crate) response: Option<&'a serde_json::Value>,
}
pub(super) fn build_observation_request(parts: ObservationRequestParts<'_>) -> ObservationRequest {
    let (response_hash, response_size_bytes) = parts.response.map_or((None, None), |value| {
        serde_json::to_vec(value)
            .ok()
            .map_or((None, None), |bytes| {
                (
                    Some(hex::encode(sha2::Sha256::digest(&bytes))),
                    Some(bytes.len() as u64),
                )
            })
    });
    ObservationRequest {
        event_type: parts.event_type.to_string(),
        request_id: parts.request_id.to_string(),
        tenant_id: parts.tenant_id.to_string(),
        product_id: parts.product_id.to_string(),
        method: parts.method.to_string(),
        path: parts.path.to_string(),
        cache_key: parts.cache_key,
        status: parts.status,
        service_total_ms: parts.service_total_ms,
        response_hash,
        response_size_bytes,
        occurred_at_unix_ms: chrono::Utc::now().timestamp_millis(),
    }
}
pub(super) fn compute_simulated_sleep_ms(
    decision: &RuntimeDecision,
    actual_elapsed: Duration,
) -> u64 {
    let jitter = if decision.jitter_max_ms > decision.jitter_min_ms {
        rand::rng().random_range(decision.jitter_min_ms..=decision.jitter_max_ms)
    } else {
        decision.jitter_min_ms
    };
    let target_delay_ms = decision.latency_baseline_ms.saturating_add(jitter);
    target_delay_ms
        .saturating_sub(mazbri_core::num::millis_u64(actual_elapsed))
        .min(decision.max_simulated_delay_ms)
}
pub(super) fn enqueue_cbpro_observation(state: &ProxyState, observation: ObservationRequest) {
    if let Some(tx) = state.cbpro_observation_tx.as_ref()
        && let Err(error) = tx.try_send(observation)
    {
        debug!(error = % error, "CBPro observation queue full, dropping event");
    }
}
pub(super) fn build_fallback_cache_key(tenant_id: &str, req: &GatewayRequest) -> String {
    canonical_request_sha256(req, Some(tenant_id), true)
}
pub(super) fn request_body_as_json(body: Option<&GatewayRequestBody>) -> Option<serde_json::Value> {
    body.and_then(|b| serde_json::from_str(b.as_raw_json_str()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_eligibility_allows_readonly_post_and_blocks_writes_and_fingerprinted_requests() {
        let get_req: GatewayRequest =
            serde_json::from_str(r#"{"product_id":"p1","path":"/v1/q","method":"GET"}"#).unwrap();
        let head_req: GatewayRequest =
            serde_json::from_str(r#"{"product_id":"p1","path":"/v1/q","method":"HEAD"}"#).unwrap();
        let readonly_post: GatewayRequest = serde_json::from_str(
            r#"{"product_id":"p1","path":"/v1/query","method":"POST","body":{"id":"1"}}"#,
        )
        .unwrap();
        let fingerprinted_post: GatewayRequest = serde_json::from_str(
            r#"{"product_id":"p1","path":"/v1/pay","method":"POST","fingerprint":"fp-123"}"#,
        )
        .unwrap();
        let put_req: GatewayRequest =
            serde_json::from_str(r#"{"product_id":"p1","path":"/v1/x","method":"PUT"}"#).unwrap();
        let delete_req: GatewayRequest =
            serde_json::from_str(r#"{"product_id":"p1","path":"/v1/x","method":"DELETE"}"#)
                .unwrap();
        let patch_req: GatewayRequest =
            serde_json::from_str(r#"{"product_id":"p1","path":"/v1/x","method":"PATCH"}"#).unwrap();

        assert!(is_cbpro_fallback_eligible(&get_req));
        assert!(is_cbpro_fallback_eligible(&head_req));
        assert!(is_cbpro_fallback_eligible(&readonly_post));
        assert!(!is_cbpro_fallback_eligible(&fingerprinted_post));
        assert!(!is_cbpro_fallback_eligible(&put_req));
        assert!(!is_cbpro_fallback_eligible(&delete_req));
        assert!(!is_cbpro_fallback_eligible(&patch_req));
    }

    #[tokio::test]
    async fn cbpro_fallback_keyring_sealing_isolates_tenants_and_rejects_unsealed() {
        use crate::crypto::TenantCryptoState;
        use mazbri_core::crypto::supplier_secrets::RootMaterialKeyring;
        use mazbri_core::redis::RedisClient;

        let redis = RedisClient::unconnected("redis://127.0.0.1:1").unwrap();
        let kr1 = RootMaterialKeyring::from_raw_keys(
            Some("v1".into()),
            true,
            [("v1".into(), [0x33u8; 32])],
        )
        .unwrap();
        let kr2 = RootMaterialKeyring::from_raw_keys(
            Some("v2".into()),
            true,
            [("v1".into(), [0x33u8; 32]), ("v2".into(), [0x44u8; 32])],
        )
        .unwrap();
        let crypto_a = TenantCryptoState::for_test_with_keyring(redis.clone(), kr1);
        let crypto_b = TenantCryptoState::for_test_with_keyring(redis, kr2);

        let tenant_a = Uuid::new_v4();
        let tenant_b = Uuid::new_v4();
        let cache_key = "cbpro-key-readonly-post";
        let snapshot = FallbackSnapshot {
            status: 200,
            data: serde_json::json!({ "id_card": "310101199001019999", "ok": true }),
        };
        let plain = serde_json::to_vec(&snapshot).unwrap();
        let (key_version, ciphertext) = crypto_a
            .seal_shared_store(CBPRO_FALLBACK_SEAL_DOMAIN, tenant_a, cache_key, &plain)
            .await
            .unwrap();
        let env = SealedFallbackEnvelope {
            sealed: true,
            key_version,
            ciphertext_b64: STANDARD.encode(&ciphertext),
        };
        let env_json = serde_json::to_string(&env).unwrap();
        assert!(!env_json.contains("310101199001019999"));

        // Replica B with rotated keyring (v1 + v2) unseals replica A's v1 ciphertext.
        let opened = crypto_b
            .open_shared_store(
                &env.key_version,
                CBPRO_FALLBACK_SEAL_DOMAIN,
                tenant_a,
                cache_key,
                &ciphertext,
            )
            .await
            .unwrap();
        let decoded: FallbackSnapshot = serde_json::from_slice(&opened).unwrap();
        assert_eq!(decoded.status, 200);
        assert_eq!(decoded.data["id_card"], "310101199001019999");

        // Cross-tenant AAD mismatch fails closed.
        assert!(
            crypto_b
                .open_shared_store(
                    &env.key_version,
                    CBPRO_FALLBACK_SEAL_DOMAIN,
                    tenant_b,
                    cache_key,
                    &ciphertext,
                )
                .await
                .is_err()
        );
    }
}
