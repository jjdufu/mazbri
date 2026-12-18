use super::{
    Deserialize, Digest, Duration, FallbackRequest, FallbackSnapshot, GatewayRequest,
    GatewayRequestBody, Instant, MazbriClaims, ObservationRequest, ProxyBody, ProxyState, RngExt,
    RuntimeDecision, RuntimeDecisionRequest, Serialize, UpstreamResponse, Uuid, ValidatedJsonStr,
    debug, info, warn,
};
use crate::gateway::validation::{MAX_BODY_SIZE, canonical_request_sha256};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use mazbri_billing::ServedBy;
use mazbri_core::channel_egress::BodyMatchRule;
use mazbri_payload_vault::{VaultAadContext, sha256_hex};
use mazbri_product::model::{CBProPolicyConfig, TenantProductDetail};
use mazbri_product::{compute_biz_fingerprint, resolve_cbpro_scope_key};
use mazbri_rpc::{SnapshotLookupRequest, SnapshotLookupResponse, SnapshotPayload};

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

pub(crate) fn resolve_cbpro_scope_and_fingerprint(
    state: &ProxyState,
    claims: &MazbriClaims,
    req: &GatewayRequest,
    policy: &CBProPolicyConfig,
    is_encrypted_tenant: bool,
) -> (String, String) {
    let has_route_override = state
        .route_engine
        .load()
        .has_tenant_override(&claims.tenant_id, &req.product_id);
    let scope_key = resolve_cbpro_scope_key(
        &claims.tenant_id,
        policy,
        has_route_override,
        is_encrypted_tenant,
    )
    .to_string();
    let query_str = req
        .query
        .as_ref()
        .and_then(|q| serde_urlencoded::to_string(q).ok())
        .unwrap_or_default();
    let headers_vec: Vec<(&str, &str)> = req
        .headers
        .as_ref()
        .map_or_default(|h| h.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect());
    let json_body = request_body_as_json(req.body.as_ref());
    let biz_fingerprint = compute_biz_fingerprint(
        &scope_key,
        policy,
        &req.method,
        &req.path,
        &query_str,
        headers_vec,
        json_body.as_ref(),
    );
    (scope_key, biz_fingerprint)
}

#[must_use]
pub(crate) fn is_cbpro_cost_saving_eligible(
    req: &GatewayRequest,
    detail: &TenantProductDetail,
) -> bool {
    if !detail.cb_pro_enabled {
        return false;
    }
    let policy = &detail.config.cbpro;
    if policy.mode.trim() != "cost_saving" || policy.base_ttl_secs == 0 {
        return false;
    }
    let method = req.method.trim().to_ascii_uppercase();
    let in_cacheable_list = policy
        .cacheable_methods
        .iter()
        .any(|m| m.trim().eq_ignore_ascii_case(&method));
    if !in_cacheable_list {
        return false;
    }
    match method.as_str() {
        "GET" | "HEAD" => true,
        "POST" => policy.allow_body_cache || !policy.fingerprint_fields.is_empty(),
        _ => false,
    }
}

#[must_use]
pub(crate) fn is_snapshot_within_dual_ttl(
    resp: &SnapshotLookupResponse,
    policy: &CBProPolicyConfig,
    now_ms: i64,
) -> bool {
    if resp.is_expired || now_ms > resp.expires_at_unix_ms {
        return false;
    }
    let caller_window_ms =
        i64::try_from(policy.base_ttl_secs.saturating_mul(1_000)).unwrap_or(i64::MAX);
    let caller_deadline_ms = resp.upstream_at_unix_ms.saturating_add(caller_window_ms);
    now_ms <= caller_deadline_ms
}

#[must_use]
pub(crate) fn extract_pure_business_bytes(body: &ProxyBody) -> Vec<u8> {
    match body {
        ProxyBody::Empty => Vec::new(),
        ProxyBody::ValidatedJsonRawStr(v) => v.as_str().as_bytes().to_vec(),
        ProxyBody::JsonRawStr(r) => r.as_bytes().to_vec(),
        ProxyBody::JsonValue(v) => serde_json::to_vec(v).unwrap_or_default(),
        ProxyBody::Text(t) => t.as_bytes().to_vec(),
        ProxyBody::Binary(b) => b.clone(),
    }
}

#[must_use]
pub(crate) fn matches_cacheable_biz_rule(body: &ProxyBody, rule: Option<&BodyMatchRule>) -> bool {
    let Some(rule) = rule else {
        return true;
    };
    let val = match body {
        ProxyBody::JsonValue(v) => v.clone(),
        ProxyBody::ValidatedJsonRawStr(v) => {
            let Ok(parsed) = serde_json::from_str::<serde_json::Value>(v.as_str()) else {
                return false;
            };
            parsed
        }
        ProxyBody::JsonRawStr(r) => {
            let Ok(parsed) = serde_json::from_str::<serde_json::Value>(r.as_ref()) else {
                return false;
            };
            parsed
        }
        ProxyBody::Empty | ProxyBody::Text(_) | ProxyBody::Binary(_) => return false,
    };
    mazbri_core::json_path::extract_by_path(&val, &rule.path)
        .is_some_and(|extracted| rule.equals.contains(&extracted))
}

#[must_use]
pub(crate) fn reconstruct_upstream_response_from_bytes(
    plain: Vec<u8>,
    content_type: &str,
) -> UpstreamResponse {
    let body_bytes_len = u64::try_from(plain.len()).unwrap_or(u64::MAX);
    let body = match String::from_utf8(plain) {
        Ok(text) => match ValidatedJsonStr::try_parse(text) {
            Ok(validated) => ProxyBody::ValidatedJsonRawStr(validated),
            Err(raw_text) => {
                if content_type
                    .trim()
                    .to_ascii_lowercase()
                    .starts_with("text/")
                {
                    ProxyBody::Text(raw_text)
                } else {
                    ProxyBody::Binary(raw_text.into_bytes())
                }
            }
        },
        Err(err) => ProxyBody::Binary(err.into_bytes()),
    };
    let effective_ct = if content_type.trim().is_empty() {
        "application/json".to_string()
    } else {
        content_type.to_string()
    };
    UpstreamResponse {
        status: 200,
        body,
        error: String::new(),
        content_type: Some(effective_ct),
        body_bytes_len,
        upstream_wire_duration: Duration::ZERO,
        upstream_request_id: String::new(),
    }
}

fn snapshot_has_string_at_pdf_path(plain: &[u8], pdf_path: &str) -> bool {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(plain) else {
        return false;
    };
    matches!(
        mazbri_core::json_path::extract_by_path(&val, pdf_path),
        Some(serde_json::Value::String(s)) if !s.trim().is_empty()
    )
}

async fn unseal_inline_snapshot(
    state: &ProxyState,
    scope_key: &str,
    product_id: &str,
    biz_fingerprint: &str,
    sealed_bytes: &[u8],
    expected_sha256: &str,
) -> Option<(Vec<u8>, ServedBy, Option<String>)> {
    let plain = match state
        .keyring_provider
        .open_envelope(
            VaultAadContext::SnapshotInline {
                scope_key,
                product_id,
                biz_fingerprint,
            },
            sealed_bytes,
            MAX_BODY_SIZE,
        )
        .await
    {
        Ok(bytes) => bytes,
        Err(err) => {
            warn!(
                scope_key = %scope_key,
                product_id = %product_id,
                error = %err,
                "CBPro inline snapshot unseal failed; falling back"
            );
            return None;
        }
    };
    if sha256_hex(&plain) != expected_sha256 {
        warn!(
            scope_key = %scope_key,
            product_id = %product_id,
            "CBPro inline snapshot sha256 mismatch; falling back"
        );
        return None;
    }
    Some((plain, ServedBy::CbproInline, None))
}

async fn unseal_vault_snapshot(
    state: &ProxyState,
    scope_key: &str,
    product_id: &str,
    snap_key: &str,
    pdf_object_key: Option<String>,
    expected_sha256: &str,
) -> Option<(Vec<u8>, ServedBy, Option<String>)> {
    let vault_store = state.payload_vault.as_ref()?;
    let sealed = match vault_store
        .get_object(snap_key, MAX_BODY_SIZE + 65_536)
        .await
    {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            warn!(
                scope_key = %scope_key,
                product_id = %product_id,
                object_key = %snap_key,
                "CBPro vault snapshot object missing in RustFS; falling back"
            );
            return None;
        }
        Err(err) => {
            warn!(
                scope_key = %scope_key,
                product_id = %product_id,
                object_key = %snap_key,
                error = %err,
                "CBPro vault snapshot RustFS fetch failed; falling back"
            );
            return None;
        }
    };
    let plain = match state
        .keyring_provider
        .open_envelope(
            VaultAadContext::SnapshotVault {
                scope_key,
                object_key: snap_key,
            },
            &sealed,
            MAX_BODY_SIZE,
        )
        .await
    {
        Ok(bytes) => bytes,
        Err(err) => {
            warn!(
                scope_key = %scope_key,
                product_id = %product_id,
                object_key = %snap_key,
                error = %err,
                "CBPro vault snapshot unseal failed; falling back"
            );
            return None;
        }
    };
    if sha256_hex(&plain) != expected_sha256 {
        warn!(
            scope_key = %scope_key,
            product_id = %product_id,
            object_key = %snap_key,
            "CBPro vault snapshot sha256 mismatch; falling back"
        );
        return None;
    }
    Some((plain, ServedBy::CbproVault, pdf_object_key))
}

async fn unseal_snapshot_payload(
    state: &ProxyState,
    scope_key: &str,
    product_id: &str,
    biz_fingerprint: &str,
    resp: &SnapshotLookupResponse,
) -> Option<(Vec<u8>, ServedBy, Option<String>)> {
    match &resp.payload {
        SnapshotPayload::None => None,
        SnapshotPayload::Inline { sealed_bytes } => {
            unseal_inline_snapshot(
                state,
                scope_key,
                product_id,
                biz_fingerprint,
                sealed_bytes,
                &resp.response_sha256,
            )
            .await
        }
        SnapshotPayload::Vault {
            snapshot_object_key,
            pdf_object_key,
        } => {
            let snap_key = snapshot_object_key.as_deref().filter(|k| !k.is_empty())?;
            unseal_vault_snapshot(
                state,
                scope_key,
                product_id,
                snap_key,
                pdf_object_key.clone(),
                &resp.response_sha256,
            )
            .await
        }
    }
}

pub(crate) async fn apply_simulated_delay_for_hit(
    state: &ProxyState,
    req: &GatewayRequest,
    claims: &MazbriClaims,
    cache_key: &str,
    policy: &CBProPolicyConfig,
    lookup_started_at: Instant,
) -> u64 {
    let runtime_decision = resolve_runtime_decision(state, req, claims, cache_key).await;
    let sleep_ms = compute_segmented_simulated_sleep_ms(
        policy,
        &runtime_decision,
        lookup_started_at.elapsed(),
    );
    if sleep_ms == 0 {
        return 0;
    }
    let sleep_started = Instant::now();
    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
    mazbri_core::num::micros_u64(sleep_started.elapsed())
}

pub(crate) async fn try_cbpro_cost_saving_direct(
    state: &ProxyState,
    req: &GatewayRequest,
    claims: &MazbriClaims,
    request_id: &str,
    policy: &CBProPolicyConfig,
    scope_key: &str,
    biz_fingerprint: &str,
) -> Option<(UpstreamResponse, ServedBy, Option<String>, u64)> {
    let cbpro_client = state.cbpro_client.as_ref()?;
    let lookup_started_at = Instant::now();
    let resp = cbpro_client
        .get_snapshot(SnapshotLookupRequest {
            scope_key: scope_key.to_string(),
            product_id: req.product_id.to_string(),
            biz_fingerprint: biz_fingerprint.to_string(),
            allow_expired_for_fallback: false,
        })
        .await;
    let now_ms = chrono::Utc::now().timestamp_millis();
    if !resp.hit || !is_snapshot_within_dual_ttl(&resp, policy, now_ms) {
        enqueue_cbpro_observation(
            state,
            build_observation_request(ObservationRequestParts {
                event_type: "cbpro_cache_miss",
                request_id,
                tenant_id: &claims.tenant_id,
                product_id: &req.product_id,
                method: &req.method,
                path: &req.path,
                cache_key: Some(biz_fingerprint.to_string()),
                status: None,
                service_total_ms: None,
                response_hash: None,
                response_size_bytes: None,
                upstream_wire_us: None,
            }),
        );
        return None;
    }
    let (plain, served_by, pdf_object_key) =
        unseal_snapshot_payload(state, scope_key, &req.product_id, biz_fingerprint, &resp).await?;
    if let Some(ref pdf_path) = policy.pdf_cache_url_jsonpath
        && pdf_object_key.is_none()
        && snapshot_has_string_at_pdf_path(&plain, pdf_path)
    {
        warn!(
            request_id = %request_id,
            product_id = %req.product_id,
            "CBPro snapshot has pdf_cache_url_jsonpath without ready pdf_object_key; falling back to live upstream"
        );
        return None;
    }
    let sim_delay_us = apply_simulated_delay_for_hit(
        state,
        req,
        claims,
        biz_fingerprint,
        policy,
        lookup_started_at,
    )
    .await;
    let plain_len = u64::try_from(plain.len()).unwrap_or(u64::MAX);
    enqueue_cbpro_observation(
        state,
        build_observation_request(ObservationRequestParts {
            event_type: "cbpro_cache_hit",
            request_id,
            tenant_id: &claims.tenant_id,
            product_id: &req.product_id,
            method: &req.method,
            path: &req.path,
            cache_key: Some(biz_fingerprint.to_string()),
            status: Some(200),
            service_total_ms: Some(mazbri_core::num::millis_u64(lookup_started_at.elapsed())),
            response_hash: Some(resp.response_sha256.clone()),
            response_size_bytes: Some(plain_len),
            upstream_wire_us: None,
        }),
    );
    let upstream_resp = reconstruct_upstream_response_from_bytes(plain, &resp.response_ct);
    Some((upstream_resp, served_by, pdf_object_key, sim_delay_us))
}

pub(super) fn emit_upstream_success_observation(
    state: &ProxyState,
    req: &GatewayRequest,
    claims: &MazbriClaims,
    request_id: &str,
    response: &UpstreamResponse,
    biz_fingerprint: &str,
) {
    if state.cbpro_observation_tx.is_none() {
        return;
    }
    let cache_key = if biz_fingerprint.is_empty() {
        build_fallback_cache_key(&claims.tenant_id, req)
    } else {
        biz_fingerprint.to_string()
    };
    let wire_us = u64::try_from(response.upstream_wire_duration.as_micros()).unwrap_or(u64::MAX);
    enqueue_cbpro_observation(
        state,
        build_observation_request(ObservationRequestParts {
            event_type: "upstream_success",
            request_id,
            tenant_id: &claims.tenant_id,
            product_id: &req.product_id,
            method: &req.method,
            path: &req.path,
            cache_key: Some(cache_key),
            status: Some(response.status),
            service_total_ms: Some(mazbri_core::num::millis_u64(
                response.upstream_wire_duration,
            )),
            response_hash: None,
            response_size_bytes: Some(response.body_bytes_len),
            upstream_wire_us: Some(wire_us),
        }),
    );
}

pub(super) struct FallbackCallArgs<'a> {
    pub(super) state: &'a ProxyState,
    pub(super) req: &'a GatewayRequest,
    pub(super) claims: &'a MazbriClaims,
    pub(super) request_id: &'a str,
    pub(super) failure_kind: &'a str,
    pub(super) is_encrypted_tenant: bool,
    pub(super) policy: &'a CBProPolicyConfig,
    pub(super) scope_key: &'a str,
    pub(super) biz_fingerprint: &'a str,
}

pub(super) async fn try_cbpro_fallback(
    args: FallbackCallArgs<'_>,
) -> Option<(UpstreamResponse, Option<String>, u64)> {
    if !is_cbpro_fallback_eligible(args.req) {
        return None;
    }
    let cbpro_client = args.state.cbpro_client.as_ref()?;
    if args.state.payload_archive.is_some()
        && args.policy.vault_capture_mode.trim() == "audit_and_cbpro"
        && !args.biz_fingerprint.is_empty()
    {
        return try_vault_snapshot_fallback(&args, cbpro_client).await;
    }
    try_legacy_cbpro_fallback(&args, cbpro_client).await
}

async fn try_vault_snapshot_fallback(
    args: &FallbackCallArgs<'_>,
    cbpro_client: &crate::cbpro_client::CBProClient,
) -> Option<(UpstreamResponse, Option<String>, u64)> {
    let lookup_started_at = Instant::now();
    let resp = cbpro_client
        .get_snapshot(SnapshotLookupRequest {
            scope_key: args.scope_key.to_string(),
            product_id: args.req.product_id.to_string(),
            biz_fingerprint: args.biz_fingerprint.to_string(),
            allow_expired_for_fallback: true,
        })
        .await;
    if !resp.hit {
        enqueue_cbpro_observation(
            args.state,
            build_observation_request(ObservationRequestParts {
                event_type: "cbpro_cache_miss",
                request_id: args.request_id,
                tenant_id: &args.claims.tenant_id,
                product_id: &args.req.product_id,
                method: &args.req.method,
                path: &args.req.path,
                cache_key: Some(args.biz_fingerprint.to_string()),
                status: None,
                service_total_ms: None,
                response_hash: None,
                response_size_bytes: None,
                upstream_wire_us: None,
            }),
        );
        return None;
    }
    let (plain, _served_by, pdf_object_key) = unseal_snapshot_payload(
        args.state,
        args.scope_key,
        &args.req.product_id,
        args.biz_fingerprint,
        &resp,
    )
    .await?;
    let sim_delay_us = apply_simulated_delay_for_hit(
        args.state,
        args.req,
        args.claims,
        args.biz_fingerprint,
        args.policy,
        lookup_started_at,
    )
    .await;
    let plain_len = u64::try_from(plain.len()).unwrap_or(u64::MAX);
    enqueue_cbpro_observation(
        args.state,
        build_observation_request(ObservationRequestParts {
            event_type: "cbpro_cache_hit",
            request_id: args.request_id,
            tenant_id: &args.claims.tenant_id,
            product_id: &args.req.product_id,
            method: &args.req.method,
            path: &args.req.path,
            cache_key: Some(args.biz_fingerprint.to_string()),
            status: Some(200),
            service_total_ms: Some(mazbri_core::num::millis_u64(lookup_started_at.elapsed())),
            response_hash: Some(resp.response_sha256.clone()),
            response_size_bytes: Some(plain_len),
            upstream_wire_us: None,
        }),
    );
    info!(
        request_id = %args.request_id,
        product_id = %args.req.product_id,
        tenant_id = %args.claims.tenant_id,
        failure_kind = args.failure_kind,
        "Served response from CBPro vault fallback snapshot"
    );
    info!(
        target: mazbri_core::trace_spans::SPAN_EVENT_TARGET,
        failure_kind = args.failure_kind,
        status = 200u16,
        "cbpro.fallback"
    );
    Some((
        reconstruct_upstream_response_from_bytes(plain, &resp.response_ct),
        pdf_object_key,
        sim_delay_us,
    ))
}

fn record_legacy_fallback_hit(
    args: &FallbackCallArgs<'_>,
    cache_key: String,
    source: &mazbri_rpc::FallbackSource,
    snapshot: &FallbackSnapshot,
    lookup_started_at: Instant,
) -> u64 {
    let resp_size = serde_json::to_vec(&snapshot.data)
        .ok()
        .map(|b| u64::try_from(b.len()).unwrap_or(u64::MAX));
    enqueue_cbpro_observation(
        args.state,
        build_observation_request(ObservationRequestParts {
            event_type: "cbpro_cache_hit",
            request_id: args.request_id,
            tenant_id: &args.claims.tenant_id,
            product_id: &args.req.product_id,
            method: &args.req.method,
            path: &args.req.path,
            cache_key: Some(cache_key),
            status: Some(snapshot.status),
            service_total_ms: Some(mazbri_core::num::millis_u64(lookup_started_at.elapsed())),
            response_hash: None,
            response_size_bytes: resp_size,
            upstream_wire_us: None,
        }),
    );
    info!(
        request_id = %args.request_id,
        product_id = %args.req.product_id,
        tenant_id = %args.claims.tenant_id,
        source = ?source,
        failure_kind = args.failure_kind,
        "Served response from CBPro fallback snapshot"
    );
    info!(
        target: mazbri_core::trace_spans::SPAN_EVENT_TARGET,
        failure_kind = args.failure_kind,
        status = snapshot.status,
        "cbpro.fallback"
    );
    resp_size.unwrap_or(0)
}

async fn try_legacy_cbpro_fallback(
    args: &FallbackCallArgs<'_>,
    cbpro_client: &crate::cbpro_client::CBProClient,
) -> Option<(UpstreamResponse, Option<String>, u64)> {
    let cache_key = build_fallback_cache_key(&args.claims.tenant_id, args.req);
    let lookup_started_at = Instant::now();
    let fallback = cbpro_client
        .get_fallback(FallbackRequest {
            product_id: args.req.product_id.to_string(),
            tenant_id: args.claims.tenant_id.to_string(),
            cache_key: cache_key.clone(),
            path: args.req.path.clone(),
            body: if args.is_encrypted_tenant {
                None
            } else {
                request_body_as_json(args.req.body.as_ref())
            },
        })
        .await;
    if !fallback.available {
        enqueue_cbpro_observation(
            args.state,
            build_observation_request(ObservationRequestParts {
                event_type: "cbpro_cache_miss",
                request_id: args.request_id,
                tenant_id: &args.claims.tenant_id,
                product_id: &args.req.product_id,
                method: &args.req.method,
                path: &args.req.path,
                cache_key: Some(cache_key.clone()),
                status: None,
                service_total_ms: None,
                response_hash: None,
                response_size_bytes: None,
                upstream_wire_us: None,
            }),
        );
        debug!(
            request_id = %args.request_id,
            product_id = %args.req.product_id,
            tenant_id = %args.claims.tenant_id,
            cache_key = %cache_key,
            failure_kind = args.failure_kind,
            "CBPro fallback not available"
        );
        return None;
    }
    let raw_data = fallback.data?;
    let snapshot = decode_fallback_snapshot_value(
        args.state,
        &args.claims.tenant_id,
        &cache_key,
        raw_data,
        args.is_encrypted_tenant,
    )
    .await?;
    let sim_delay_us = apply_simulated_delay_for_hit(
        args.state,
        args.req,
        args.claims,
        &cache_key,
        args.policy,
        lookup_started_at,
    )
    .await;
    let body_bytes_len = record_legacy_fallback_hit(
        args,
        cache_key,
        &fallback.source,
        &snapshot,
        lookup_started_at,
    );
    Some((
        UpstreamResponse {
            status: snapshot.status,
            body: ProxyBody::JsonValue(snapshot.data),
            error: String::new(),
            content_type: Some("application/json; charset=utf-8".to_string()),
            body_bytes_len,
            upstream_wire_duration: Duration::ZERO,
            upstream_request_id: String::new(),
        },
        None,
        sim_delay_us,
    ))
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
    pub(crate) response_hash: Option<String>,
    pub(crate) response_size_bytes: Option<u64>,
    pub(crate) upstream_wire_us: Option<u64>,
}
pub(super) fn build_observation_request(parts: ObservationRequestParts<'_>) -> ObservationRequest {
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
        response_hash: parts.response_hash,
        response_size_bytes: parts.response_size_bytes,
        occurred_at_unix_ms: chrono::Utc::now().timestamp_millis(),
        upstream_wire_us: parts.upstream_wire_us,
    }
}

fn sample_inclusive(rng: &mut impl RngExt, lo: u64, hi: u64) -> u64 {
    if lo >= hi {
        lo
    } else {
        rng.random_range(lo..=hi)
    }
}

#[must_use]
pub(crate) fn compute_segmented_simulated_sleep_ms(
    policy: &CBProPolicyConfig,
    decision: &RuntimeDecision,
    actual_elapsed: Duration,
) -> u64 {
    let mode = policy.sim_delay_mode.trim();
    if mode == "off" || !policy.latency.latency_simulation_enabled {
        return 0;
    }
    let cap = policy.latency.max_simulated_delay_ms;
    let mut rng = rand::rng();
    let target_ms = if mode == "auto_quantile" {
        let p50 = decision.latency_p50_ms.min(cap);
        let p75 = decision.latency_p75_ms.max(p50).min(cap);
        let p95 = decision.latency_p95_ms.max(p75).min(cap);
        let roll = rng.random_range(0u8..100);
        let (lo, hi) = if roll < 50 {
            (p50.saturating_mul(7) / 10, p50)
        } else if roll < 75 {
            (p50, p75)
        } else if roll < 95 {
            (p75, p95)
        } else {
            (p95, (p95.saturating_mul(13) / 10).min(cap))
        };
        sample_inclusive(&mut rng, lo, hi)
    } else {
        let base = policy.latency.default_simulated_latency_ms;
        let lo = base
            .saturating_add(policy.latency.latency_jitter_min_ms)
            .min(cap);
        let hi = base
            .saturating_add(policy.latency.latency_jitter_max_ms)
            .min(cap)
            .max(lo);
        if lo >= hi {
            lo
        } else {
            let span = hi - lo;
            let half1 = span / 2;
            let half2 = span - half1;
            let r1 = sample_inclusive(&mut rng, 0, half1);
            let r2 = sample_inclusive(&mut rng, 0, half2);
            lo.saturating_add(r1).saturating_add(r2)
        }
    };
    target_ms
        .saturating_sub(mazbri_core::num::millis_u64(actual_elapsed))
        .min(cap)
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

    #[test]
    fn cost_saving_eligibility_dual_ttl_and_segmented_latency_clamp_without_panic() {
        let now = chrono::Utc::now();
        let mut detail = TenantProductDetail {
            id: Uuid::now_v7(),
            product_id: Uuid::now_v7(),
            product_code: "8000000001".to_string(),
            product_name: "Verify".to_string(),
            description: None,
            timeout_secs: 10,
            enabled: true,
            cb_pro_enabled: true,
            cb_failure_threshold: 5,
            cb_success_threshold: 2,
            cb_cooldown_secs: 30,
            unit_price: "0.01".to_string(),
            currency: "CNY".to_string(),
            cb_pro_fallback: false,
            config: mazbri_product::model::TenantProductConfig::default(),
            created_at: now,
            updated_at: now,
        };
        detail.config.cbpro.mode = "cost_saving".to_string();
        detail.config.cbpro.base_ttl_secs = 600;
        detail.config.cbpro.cacheable_methods = vec!["GET".into(), "POST".into()];
        detail.config.cbpro.fingerprint_fields = vec!["$.id_no".into()];

        let post_with_fp: GatewayRequest = serde_json::from_str(
            r#"{"product_id":"8000000001","path":"/v1/verify","method":"POST","fingerprint":"idem-1","body":{"id_no":"123"}}"#,
        )
        .unwrap();
        assert!(is_cbpro_cost_saving_eligible(&post_with_fp, &detail));

        detail.config.cbpro.fingerprint_fields.clear();
        detail.config.cbpro.allow_body_cache = false;
        assert!(!is_cbpro_cost_saving_eligible(&post_with_fp, &detail));

        // Dual TTL: both expires_at_unix_ms and caller base_ttl_secs must hold without overflow.
        let mut policy = CBProPolicyConfig {
            mode: "cost_saving".into(),
            base_ttl_secs: 100,
            ..CBProPolicyConfig::default()
        };
        let resp = SnapshotLookupResponse {
            hit: true,
            is_expired: false,
            payload: SnapshotPayload::None,
            response_ct: "application/json".into(),
            response_sha256: "abc".into(),
            upstream_at_unix_ms: 1_000_000,
            expires_at_unix_ms: 2_000_000,
            error: None,
        };
        assert!(is_snapshot_within_dual_ttl(&resp, &policy, 1_100_000));
        assert!(!is_snapshot_within_dual_ttl(&resp, &policy, 1_100_001));
        policy.base_ttl_secs = u64::MAX;
        assert!(is_snapshot_within_dual_ttl(&resp, &policy, 2_000_000));
        assert!(!is_snapshot_within_dual_ttl(&resp, &policy, 2_000_001));

        // Segmented simulated delay: auto_quantile with p95 > max_simulated_delay_ms never panics.
        let mut q_policy = CBProPolicyConfig {
            sim_delay_mode: "auto_quantile".into(),
            ..CBProPolicyConfig::default()
        };
        q_policy.latency.latency_simulation_enabled = true;
        q_policy.latency.max_simulated_delay_ms = 100;
        let decision = RuntimeDecision {
            cache_key: "ck".into(),
            tenant_id: "t".into(),
            product_id: "8000000001".into(),
            method: "POST".into(),
            path: "/v1".into(),
            mode: "cost_saving".into(),
            policy_version: 1,
            latency_baseline_ms: 200,
            latency_p50_ms: 150,
            latency_p75_ms: 300,
            latency_p95_ms: 900,
            jitter_min_ms: 0,
            jitter_max_ms: 20,
            max_simulated_delay_ms: 100,
            current_ttl_secs: 600,
            validate_due: false,
            hot_level: 0,
            last_validation_status: None,
            valid_until_unix_ms: 0,
            generated_at_unix_ms: 0,
        };
        for _ in 0..100 {
            let ms = compute_segmented_simulated_sleep_ms(&q_policy, &decision, Duration::ZERO);
            assert!(ms <= 100);
        }
        q_policy.sim_delay_mode = "manual_range".into();
        q_policy.latency.default_simulated_latency_ms = 80;
        q_policy.latency.latency_jitter_min_ms = 10;
        q_policy.latency.latency_jitter_max_ms = 50;
        for _ in 0..50 {
            let ms = compute_segmented_simulated_sleep_ms(&q_policy, &decision, Duration::ZERO);
            assert!((90..=100).contains(&ms), "ms={ms}");
        }
        q_policy.sim_delay_mode = "off".into();
        assert_eq!(
            compute_segmented_simulated_sleep_ms(&q_policy, &decision, Duration::ZERO),
            0
        );
    }

    #[tokio::test]
    async fn upstream_success_observation_skips_body_hash_and_uses_body_bytes_len() {
        let tenant_uuid = Uuid::now_v7();
        let tenant_str = tenant_uuid.to_string();
        let mut app_state = crate::gateway::handler::tests::build_test_app_state(None, None);
        let (obs_tx, mut obs_rx) = tokio::sync::mpsc::channel(4);
        app_state.proxy_state.cbpro_observation_tx = Some(obs_tx);

        let claims = crate::gateway::handler::tests::sample_claims(&tenant_str);
        let req = crate::gateway::handler::tests::test_gateway_req();
        let response = UpstreamResponse {
            status: 200,
            body: ProxyBody::JsonRawStr(std::sync::Arc::from(r#"{"code":0,"payload":"ok"}"#)),
            error: String::new(),
            content_type: Some("application/json".to_string()),
            body_bytes_len: 12_345,
            upstream_wire_duration: Duration::from_micros(4_200),
            upstream_request_id: "up-obs-1".to_string(),
        };

        emit_upstream_success_observation(
            &app_state.proxy_state,
            &req,
            &claims,
            "req-obs-1",
            &response,
            "fp-obs-1",
        );

        let obs = obs_rx.try_recv().expect("observation emitted");
        assert_eq!(obs.event_type, "upstream_success");
        assert_eq!(obs.response_hash, None);
        assert_eq!(obs.response_size_bytes, Some(12_345));
        assert_eq!(obs.upstream_wire_us, Some(4_200));

        // When cbpro_observation_tx is None, early return is a no-op.
        app_state.proxy_state.cbpro_observation_tx = None;
        emit_upstream_success_observation(
            &app_state.proxy_state,
            &req,
            &claims,
            "req-obs-2",
            &response,
            "fp-obs-2",
        );
    }
}
