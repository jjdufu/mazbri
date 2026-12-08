use super::{FetchedResponse, HandlerCtx};
use crate::gateway::execution::{
    GatewayExecutionOptions, ProductBreakerThresholds, execute_gateway_request_with_event,
};
use crate::gateway::metrics::API_PROXY_DURATION_SECONDS;
use crate::gateway::response::ProxyError;
use crate::gateway::state::GatewayRequestTiming;
use mazbri_core::TraceContext;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::Instrument as _;
use uuid::Uuid;

pub(super) async fn run_route_match_stage(
    ctx: &HandlerCtx<'_>,
    tenant_uuid: Uuid,
    is_encrypted_tenant: bool,
    timing: &mut GatewayRequestTiming,
) -> (bool, String) {
    let started_at = Instant::now();
    let out = resolve_request_cache_key(ctx, tenant_uuid, is_encrypted_tenant).await;
    timing.route_match_us = mazbri_core::num::micros_u64(started_at.elapsed());
    out
}

pub(super) struct UpstreamStageArgs<'a> {
    pub(super) tenant_uuid: Uuid,
    pub(super) encryption_mode: &'a str,
    pub(super) fallback_enabled: bool,
    pub(super) breaker_thresholds: ProductBreakerThresholds,
    pub(super) cache_allowed: bool,
    pub(super) cache_key: String,
    pub(super) trace_context: &'a TraceContext,
}

pub(super) async fn run_upstream_stage(
    ctx: &HandlerCtx<'_>,
    args: UpstreamStageArgs<'_>,
    timing: &mut GatewayRequestTiming,
) -> Result<FetchedResponse, ProxyError> {
    let fetched = fetch_response(ctx, args, timing.started_at).await?;
    record_fetched_timing(&fetched, timing);
    Ok(fetched)
}

fn evaluate_cache_decision(
    cache_policy: &super::super::response_cache::TenantCachePolicy,
    tenant_id: &str,
    req: &super::super::validation::GatewayRequest,
    is_encrypted_tenant: bool,
    has_override: impl FnOnce() -> bool,
) -> (bool, String) {
    let cache_allowed = cache_policy.is_request_cacheable(&req.method, &req.path);
    if !cache_allowed {
        return (false, String::new());
    }
    let has_route_override = has_override();
    let cache_key = super::super::response_cache::build_proxy_cache_key(
        tenant_id,
        req,
        cache_policy.tenant_isolated,
        has_route_override,
        is_encrypted_tenant,
    );
    (true, cache_key)
}

async fn resolve_request_cache_key(
    ctx: &HandlerCtx<'_>,
    tenant_uuid: Uuid,
    is_encrypted_tenant: bool,
) -> (bool, String) {
    let cache_policy = super::super::response_cache::TenantCachePolicy::from(
        ctx.state
            .proxy_state
            .product_service
            .get_tenant_cache_config(tenant_uuid)
            .await,
    );
    evaluate_cache_decision(
        &cache_policy,
        &ctx.claims.tenant_id,
        ctx.req,
        is_encrypted_tenant,
        || {
            ctx.state
                .proxy_state
                .route_engine
                .load()
                .has_tenant_override(&ctx.claims.tenant_id, &ctx.req.product_id)
        },
    )
}

fn record_fetched_timing(fetched: &FetchedResponse, timing: &mut GatewayRequestTiming) {
    timing.cache_lookup_us = fetched.cache_lookup_us;
    let live_upstream = !(fetched.from_cache || fetched.from_cbpro_fallback);
    let ledger_wire_us = super::super::retry_ledger::current_upstream_wire_us();
    let wire_duration = if ledger_wire_us > 0 {
        Duration::from_micros(ledger_wire_us)
    } else if live_upstream {
        fetched.response.upstream_wire_duration
    } else {
        Duration::ZERO
    };
    timing.upstream_us = mazbri_core::num::micros_u64(wire_duration);
}

async fn fetch_response(
    ctx: &HandlerCtx<'_>,
    args: UpstreamStageArgs<'_>,
    start: Instant,
) -> Result<FetchedResponse, ProxyError> {
    let (state, request_id, claims, req) = (ctx.state, ctx.request_id, ctx.claims, ctx.req);
    let UpstreamStageArgs {
        tenant_uuid,
        encryption_mode,
        fallback_enabled,
        breaker_thresholds,
        cache_allowed,
        cache_key,
        trace_context,
    } = args;
    let is_encrypted_tenant = encryption_mode != "none";
    let (cache_hit, cache_lookup_elapsed) = if cache_allowed {
        let cache_lookup_started = Instant::now();
        let cache_span = tracing::info_span!(
            "response_cache",
            request_id = %request_id,
            product_id = %req.product_id,
            tenant_code = %claims.tenant_code,
            hit = tracing::field::Empty,
        );
        let hit = super::super::response_cache::try_get_cached_response(
            super::super::response_cache::CacheLookupArgs {
                pool: &state.proxy_state.tarpc_pool,
                endpoint: &state.proxy_state.services_config.cache,
                crypto_state: &state.proxy_state.crypto_state,
                tenant_uuid,
                tenant_id: &claims.tenant_id,
                encryption_mode,
                cache_key: &cache_key,
                cache_enabled: cache_allowed,
            },
        )
        .instrument(cache_span.clone())
        .await;
        cache_span.record("hit", hit.is_some());
        drop(cache_span);
        (hit, cache_lookup_started.elapsed())
    } else {
        (None, Duration::ZERO)
    };
    let cache_lookup_us = mazbri_core::num::micros_u64(cache_lookup_elapsed);
    if let Some(cached) = cache_hit {
        let matched_route =
            super::super::execution::match_primary_route_metadata(&state.proxy_state, claims, req);
        return Ok(FetchedResponse {
            response: cached.into_upstream(is_encrypted_tenant),
            interaction_event_id: Uuid::now_v7(),
            upstream_route: matched_route,
            from_cache: true,
            from_cbpro_fallback: false,
            cache_key,
            cache_lookup_us,
        });
    }
    match execute_gateway_request_with_event(
        &state.proxy_state,
        req,
        claims,
        request_id,
        GatewayExecutionOptions {
            fallback_enabled,
            is_encrypted_tenant,
            breaker_thresholds,
        },
        trace_context,
    )
    .await
    {
        Ok(resp) => Ok(FetchedResponse {
            response: resp.response,
            interaction_event_id: resp.interaction_event_id,
            upstream_route: resp.upstream_route,
            from_cache: false,
            from_cbpro_fallback: resp.from_cbpro_fallback,
            cache_key,
            cache_lookup_us,
        }),
        Err(e) => {
            API_PROXY_DURATION_SECONDS
                .with_label_values(&[&req.product_id, &req.method, "unknown"])
                .observe(start.elapsed().as_secs_f64());
            Err(e)
        }
    }
}

/// Populate cache after successful live upstream response (never on cache hits or `CBPro` fallback!).
pub(super) fn spawn_cache_populate(
    ctx: &HandlerCtx<'_>,
    tenant_uuid: Uuid,
    encryption_mode: &str,
    fetched: &FetchedResponse,
    cache_allowed: bool,
    trace_context: &TraceContext,
) {
    if fetched.from_cache
        || fetched.from_cbpro_fallback
        || !super::super::response_cache::should_attempt_cache_rpc(cache_allowed)
    {
        return;
    }
    let Ok(permit) =
        Arc::clone(&ctx.state.proxy_state.cache_populate_semaphore).try_acquire_owned()
    else {
        tracing::debug!(
            request_id = %ctx.request_id,
            product_id = %ctx.req.product_id,
            "Response cache populate concurrency limit (64) reached; skipping cache write"
        );
        return;
    };
    let pool = ctx.state.proxy_state.tarpc_pool.clone();
    let endpoint = ctx.state.proxy_state.services_config.cache.clone();
    let crypto_state = ctx.state.proxy_state.crypto_state.clone();
    let tenant_id = ctx.claims.tenant_id.clone();
    let encryption_mode = encryption_mode.to_string();
    let cache_key = fetched.cache_key.clone();
    let path = ctx.req.path.clone();
    let to_cache = fetched.response.clone();
    drop(mazbri_core::panic_policy::spawn_request_subtask(
        "response_cache_populate",
        trace_context.clone(),
        async move {
            let _permit = permit;
            super::super::response_cache::try_put_cached_response(
                super::super::response_cache::CacheStoreArgs {
                    pool: &pool,
                    endpoint: &endpoint,
                    crypto_state: &crypto_state,
                    tenant_uuid,
                    tenant_id: &tenant_id,
                    encryption_mode: &encryption_mode,
                    cache_key: &cache_key,
                    response: &to_cache,
                    path: &path,
                    cache_enabled: cache_allowed,
                },
            )
            .await;
        },
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::response_cache::TenantCachePolicy;
    use crate::gateway::validation::GatewayRequest;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn uncacheable_request_short_circuits_override_and_cache_key() {
        let override_called = AtomicBool::new(false);
        let req: GatewayRequest = serde_json::from_value(serde_json::json!({
            "product_id": "8000000001",
            "method": "POST",
            "path": "/v1/query",
            "body": {"a": 1}
        }))
        .expect("gateway request");
        let policy = TenantCachePolicy::default();
        let (allowed, key) = evaluate_cache_decision(&policy, "t-1", &req, false, || {
            override_called.store(true, Ordering::SeqCst);
            false
        });
        assert!(!allowed);
        assert_eq!(key, "");
        assert!(
            !override_called.load(Ordering::SeqCst),
            "uncacheable requests must skip route override lookup and SHA-256 key generation"
        );
    }
}
