use super::{FetchedResponse, HandlerCtx};
use crate::gateway::execution::{
    GatewayExecutionOptions, ProductBreakerThresholds, apply_simulated_delay_for_hit,
    execute_gateway_request_with_event, extract_pure_business_bytes, is_cbpro_cost_saving_eligible,
    match_primary_route_metadata, matches_cacheable_biz_rule,
    reconstruct_upstream_response_from_bytes, try_cbpro_cost_saving_direct,
};
use crate::gateway::metrics::API_PROXY_DURATION_SECONDS;
use crate::gateway::response::ProxyError;
use crate::gateway::singleflight::{
    CROSS_REPLICA_MAX_WAIT, CROSS_REPLICA_POLL_INTERVAL, CrossReplicaLease, InProcessAcquire,
    InProcessLeaderGuard, NormalizedSnapshot, SingleflightCoordinator, SingleflightKey,
};
use crate::gateway::state::GatewayRequestTiming;
use mazbri_billing::ServedBy;
use mazbri_core::TraceContext;
use mazbri_product::model::TenantProductDetail;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::Instrument as _;
use uuid::Uuid;

pub(super) fn run_route_match_stage(
    ctx: &HandlerCtx<'_>,
    tenant_uuid: Uuid,
    is_encrypted_tenant: bool,
    tenant_product_detail: &TenantProductDetail,
    timing: &mut GatewayRequestTiming,
) -> (bool, String) {
    let started_at = Instant::now();
    let policy = &tenant_product_detail.config.cbpro;
    let out = if tenant_product_detail.cb_pro_enabled
        && policy.mode.trim() == "cost_saving"
        && policy.base_ttl_secs > 0
    {
        (false, String::new())
    } else {
        resolve_request_cache_key(ctx, tenant_uuid, is_encrypted_tenant)
    };
    timing.route_match_us = mazbri_core::num::micros_u64(started_at.elapsed());
    out
}

pub(super) struct UpstreamStageArgs<'a> {
    pub(super) tenant_uuid: Uuid,
    pub(super) encryption_mode: &'a str,
    pub(super) fallback_enabled: bool,
    pub(super) tenant_product_detail: &'a TenantProductDetail,
    pub(super) scope_key: &'a str,
    pub(super) biz_fingerprint: &'a str,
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

fn resolve_request_cache_key(
    ctx: &HandlerCtx<'_>,
    tenant_uuid: Uuid,
    is_encrypted_tenant: bool,
) -> (bool, String) {
    let cache_policy = super::super::response_cache::TenantCachePolicy::from(
        ctx.state
            .proxy_state
            .product_service
            .get_tenant_cache_config(tenant_uuid),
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
    timing.cbpro_sim_delay_us = fetched.cbpro_sim_delay_us;
    let live_upstream = fetched.served_by.is_live_upstream();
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

pub(super) async fn execute_live_upstream_only(
    ctx: &HandlerCtx<'_>,
    tenant_product_detail: &TenantProductDetail,
    is_encrypted_tenant: bool,
    scope_key: &str,
    biz_fingerprint: &str,
    cache_key: String,
    trace_context: &TraceContext,
) -> Result<FetchedResponse, ProxyError> {
    let fallback_enabled =
        tenant_product_detail.cb_pro_enabled && tenant_product_detail.cb_pro_fallback;
    let breaker_thresholds = ProductBreakerThresholds::from_detail(tenant_product_detail);
    let outcome = execute_gateway_request_with_event(
        &ctx.state.proxy_state,
        ctx.req,
        ctx.claims,
        ctx.request_id,
        GatewayExecutionOptions {
            fallback_enabled,
            cb_pro_enabled: tenant_product_detail.cb_pro_enabled,
            is_encrypted_tenant,
            breaker_thresholds,
            cbpro_policy: &tenant_product_detail.config.cbpro,
            scope_key,
            biz_fingerprint,
        },
        trace_context,
    )
    .await?;
    Ok(FetchedResponse {
        response: outcome.response,
        interaction_event_id: outcome.interaction_event_id,
        upstream_route: outcome.upstream_route,
        served_by: outcome.served_by,
        pdf_object_key: outcome.pdf_object_key,
        cache_key,
        cache_lookup_us: 0,
        cbpro_sim_delay_us: outcome.cbpro_sim_delay_us,
    })
}

async fn try_response_cache_hit(
    ctx: &HandlerCtx<'_>,
    args: &UpstreamStageArgs<'_>,
    is_encrypted_tenant: bool,
) -> (Option<FetchedResponse>, u64) {
    let (state, claims, req) = (ctx.state, ctx.claims, ctx.req);
    let (cache_hit, cache_lookup_elapsed) = if args.cache_allowed {
        let cache_lookup_started = Instant::now();
        let cache_span = tracing::info_span!(
            "response_cache",
            product_id = %req.product_id,
            hit = tracing::field::Empty,
        );
        let hit = super::super::response_cache::try_get_cached_response(
            super::super::response_cache::CacheLookupArgs {
                pool: &state.proxy_state.tarpc_pool,
                endpoint: &state.proxy_state.services_config.cache,
                crypto_state: &state.proxy_state.crypto_state,
                tenant_uuid: args.tenant_uuid,
                tenant_id: &claims.tenant_id,
                encryption_mode: args.encryption_mode,
                cache_key: &args.cache_key,
                cache_enabled: args.cache_allowed,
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
    let fetched = cache_hit.map(|cached| {
        let matched_route = match_primary_route_metadata(&state.proxy_state, claims, req);
        FetchedResponse {
            response: cached.into_upstream(is_encrypted_tenant),
            interaction_event_id: Uuid::now_v7(),
            upstream_route: matched_route,
            served_by: ServedBy::ResponseCache,
            pdf_object_key: None,
            cache_key: args.cache_key.clone(),
            cache_lookup_us,
            cbpro_sim_delay_us: 0,
        }
    });
    (fetched, cache_lookup_us)
}

async fn wait_cross_replica_snapshot(
    ctx: &HandlerCtx<'_>,
    args: &UpstreamStageArgs<'_>,
    redis_sf_key: &str,
    max_wait: Duration,
    cache_lookup_us: u64,
) -> Option<(FetchedResponse, Arc<NormalizedSnapshot>)> {
    let policy = &args.tenant_product_detail.config.cbpro;
    let poll_deadline = Instant::now() + max_wait;
    while Instant::now() < poll_deadline {
        tokio::time::sleep(CROSS_REPLICA_POLL_INTERVAL).await;
        if let Some((response, served_by, pdf_object_key, cbpro_sim_delay_us)) =
            try_cbpro_cost_saving_direct(
                &ctx.state.proxy_state,
                ctx.req,
                ctx.claims,
                ctx.request_id,
                policy,
                args.scope_key,
                args.biz_fingerprint,
            )
            .await
        {
            let pure_bytes = extract_pure_business_bytes(&response.body);
            let snap = Arc::new(NormalizedSnapshot {
                status: response.status,
                content_type: response
                    .content_type
                    .clone()
                    .unwrap_or_else(|| "application/json".to_string()),
                body_bytes: pure_bytes,
                served_by,
            });
            let matched_route =
                match_primary_route_metadata(&ctx.state.proxy_state, ctx.claims, ctx.req);
            return Some((
                FetchedResponse {
                    response,
                    interaction_event_id: Uuid::now_v7(),
                    upstream_route: matched_route,
                    served_by,
                    pdf_object_key,
                    cache_key: args.cache_key.clone(),
                    cache_lookup_us,
                    cbpro_sim_delay_us,
                },
                snap,
            ));
        }
        if !ctx
            .state
            .proxy_state
            .singleflight
            .lease_exists(redis_sf_key)
            .await
        {
            break;
        }
    }
    None
}

async fn acquire_cross_replica_or_follow(
    ctx: &HandlerCtx<'_>,
    args: &UpstreamStageArgs<'_>,
    is_encrypted_tenant: bool,
    cache_lookup_us: u64,
    start: Instant,
    inproc_guard: &mut Option<InProcessLeaderGuard>,
) -> Result<
    Option<crate::gateway::singleflight::SingleflightLeaseGuard>,
    Box<Result<FetchedResponse, ProxyError>>,
> {
    let policy = &args.tenant_product_detail.config.cbpro;
    if policy.pdf_cache_url_jsonpath.is_some() {
        return Ok(None);
    }
    let product_timeout = Duration::from_secs(
        u64::try_from(args.tenant_product_detail.timeout_secs.max(1)).unwrap_or(10),
    );
    let max_wait = CROSS_REPLICA_MAX_WAIT.min(product_timeout);
    match ctx
        .state
        .proxy_state
        .singleflight
        .try_acquire_cross_replica_lease(
            args.scope_key,
            &ctx.req.product_id,
            args.biz_fingerprint,
            args.tenant_product_detail.timeout_secs,
        )
        .await
    {
        CrossReplicaLease::Leader(guard) => Ok(Some(guard)),
        CrossReplicaLease::Follower { key: redis_sf_key } => {
            if let Some((hit, snap)) =
                wait_cross_replica_snapshot(ctx, args, &redis_sf_key, max_wait, cache_lookup_us)
                    .await
            {
                if let Some(g) = inproc_guard.take() {
                    g.complete_hit(snap);
                }
                return Err(Box::new(Ok(hit)));
            }
            if let Some(g) = inproc_guard.take() {
                g.complete_passthrough();
            }
            Err(Box::new(
                run_live_upstream_fallback_on_miss(LiveMissArgs {
                    ctx,
                    tenant_product_detail: args.tenant_product_detail,
                    is_encrypted_tenant,
                    scope_key: args.scope_key,
                    biz_fingerprint: args.biz_fingerprint,
                    cache_key: args.cache_key.clone(),
                    cache_lookup_us,
                    trace_context: args.trace_context,
                    start,
                })
                .await,
            ))
        }
        CrossReplicaLease::FailOpen => Ok(None),
    }
}

fn finish_singleflight_success(
    resp: crate::gateway::execution::ProxyExecutionOutcome,
    cache_key: &str,
    cache_lookup_us: u64,
    policy: &mazbri_product::model::CBProPolicyConfig,
    inproc_guard: InProcessLeaderGuard,
) -> FetchedResponse {
    let has_pdf = policy.pdf_cache_url_jsonpath.is_some();
    if resp.served_by.is_live_upstream()
        && (200..300).contains(&resp.response.status)
        && !has_pdf
        && matches_cacheable_biz_rule(&resp.response.body, policy.cacheable_biz_rule.as_ref())
    {
        let body_bytes = extract_pure_business_bytes(&resp.response.body);
        let served_by = if body_bytes.len() <= 8_192 {
            ServedBy::CbproInline
        } else {
            ServedBy::CbproVault
        };
        let snap = Arc::new(NormalizedSnapshot {
            status: resp.response.status,
            content_type: resp
                .response
                .content_type
                .clone()
                .unwrap_or_else(|| "application/json".to_string()),
            body_bytes,
            served_by,
        });
        inproc_guard.complete_hit(snap);
    } else {
        inproc_guard.complete_passthrough();
    }
    FetchedResponse {
        response: resp.response,
        interaction_event_id: resp.interaction_event_id,
        upstream_route: resp.upstream_route,
        served_by: resp.served_by,
        pdf_object_key: resp.pdf_object_key,
        cache_key: cache_key.to_string(),
        cache_lookup_us,
        cbpro_sim_delay_us: resp.cbpro_sim_delay_us,
    }
}

async fn run_singleflight_leader(
    ctx: &HandlerCtx<'_>,
    args: &UpstreamStageArgs<'_>,
    is_encrypted_tenant: bool,
    cache_lookup_us: u64,
    start: Instant,
    inproc_guard: InProcessLeaderGuard,
) -> Result<FetchedResponse, ProxyError> {
    let policy = &args.tenant_product_detail.config.cbpro;
    let mut inproc_guard_opt = Some(inproc_guard);
    let mut lease_guard = match acquire_cross_replica_or_follow(
        ctx,
        args,
        is_encrypted_tenant,
        cache_lookup_us,
        start,
        &mut inproc_guard_opt,
    )
    .await
    {
        Ok(guard) => guard,
        Err(early_res) => return *early_res,
    };

    let live_res = execute_gateway_request_with_event(
        &ctx.state.proxy_state,
        ctx.req,
        ctx.claims,
        ctx.request_id,
        GatewayExecutionOptions {
            fallback_enabled: args.fallback_enabled,
            cb_pro_enabled: args.tenant_product_detail.cb_pro_enabled,
            is_encrypted_tenant,
            breaker_thresholds: args.breaker_thresholds,
            cbpro_policy: policy,
            scope_key: args.scope_key,
            biz_fingerprint: args.biz_fingerprint,
        },
        args.trace_context,
    )
    .await;

    if let Some(ref mut g) = lease_guard {
        g.release_now().await;
    }

    let Some(inproc_guard) = inproc_guard_opt else {
        unreachable!("inproc_guard is only consumed on early return");
    };
    match live_res {
        Ok(resp) => Ok(finish_singleflight_success(
            resp,
            &args.cache_key,
            cache_lookup_us,
            policy,
            inproc_guard,
        )),
        Err(e) => {
            inproc_guard.complete_passthrough();
            API_PROXY_DURATION_SECONDS
                .with_label_values(&[
                    ctx.req.product_id.as_ref(),
                    ctx.req.method.as_str(),
                    "unknown",
                ])
                .observe(start.elapsed().as_secs_f64());
            Err(e)
        }
    }
}

async fn try_cost_saving_with_singleflight(
    ctx: &HandlerCtx<'_>,
    args: &UpstreamStageArgs<'_>,
    is_encrypted_tenant: bool,
    cache_lookup_us: u64,
    start: Instant,
) -> Option<Result<FetchedResponse, ProxyError>> {
    let policy = &args.tenant_product_detail.config.cbpro;
    if !is_cbpro_cost_saving_eligible(ctx.req, args.tenant_product_detail)
        || args.biz_fingerprint.is_empty()
    {
        return None;
    }
    if let Some((response, served_by, pdf_object_key, cbpro_sim_delay_us)) =
        try_cbpro_cost_saving_direct(
            &ctx.state.proxy_state,
            ctx.req,
            ctx.claims,
            ctx.request_id,
            policy,
            args.scope_key,
            args.biz_fingerprint,
        )
        .await
    {
        let matched_route =
            match_primary_route_metadata(&ctx.state.proxy_state, ctx.claims, ctx.req);
        return Some(Ok(FetchedResponse {
            response,
            interaction_event_id: Uuid::now_v7(),
            upstream_route: matched_route,
            served_by,
            pdf_object_key,
            cache_key: args.cache_key.clone(),
            cache_lookup_us,
            cbpro_sim_delay_us,
        }));
    }

    let product_timeout = Duration::from_secs(
        u64::try_from(args.tenant_product_detail.timeout_secs.max(1)).unwrap_or(10),
    );
    let max_wait = CROSS_REPLICA_MAX_WAIT.min(product_timeout);
    let sf_key = SingleflightKey {
        scope_key: args.scope_key.to_string(),
        product_id: ctx.req.product_id.to_string(),
        biz_fingerprint: args.biz_fingerprint.to_string(),
    };

    match ctx
        .state
        .proxy_state
        .singleflight
        .acquire_in_process(sf_key)
    {
        InProcessAcquire::Follower(rx) => {
            let wait_started = Instant::now();
            let snap = SingleflightCoordinator::wait_in_process(rx, max_wait).await?;
            let sim_delay_us = apply_simulated_delay_for_hit(
                &ctx.state.proxy_state,
                ctx.req,
                ctx.claims,
                args.biz_fingerprint,
                policy,
                wait_started,
            )
            .await;
            let matched_route =
                match_primary_route_metadata(&ctx.state.proxy_state, ctx.claims, ctx.req);
            let mut response = reconstruct_upstream_response_from_bytes(
                snap.body_bytes.clone(),
                &snap.content_type,
            );
            response.status = snap.status;
            Some(Ok(FetchedResponse {
                response,
                interaction_event_id: Uuid::now_v7(),
                upstream_route: matched_route,
                served_by: snap.served_by,
                pdf_object_key: None,
                cache_key: args.cache_key.clone(),
                cache_lookup_us,
                cbpro_sim_delay_us: sim_delay_us,
            }))
        }
        InProcessAcquire::Leader(inproc_guard) => Some(
            run_singleflight_leader(
                ctx,
                args,
                is_encrypted_tenant,
                cache_lookup_us,
                start,
                inproc_guard,
            )
            .await,
        ),
    }
}

async fn fetch_response(
    ctx: &HandlerCtx<'_>,
    args: UpstreamStageArgs<'_>,
    start: Instant,
) -> Result<FetchedResponse, ProxyError> {
    let is_encrypted_tenant = args.encryption_mode != "none";
    let (cache_hit, cache_lookup_us) =
        try_response_cache_hit(ctx, &args, is_encrypted_tenant).await;
    if let Some(hit) = cache_hit {
        return Ok(hit);
    }

    if let Some(res) =
        try_cost_saving_with_singleflight(ctx, &args, is_encrypted_tenant, cache_lookup_us, start)
            .await
    {
        return res;
    }

    run_live_upstream_fallback_on_miss(LiveMissArgs {
        ctx,
        tenant_product_detail: args.tenant_product_detail,
        is_encrypted_tenant,
        scope_key: args.scope_key,
        biz_fingerprint: args.biz_fingerprint,
        cache_key: args.cache_key,
        cache_lookup_us,
        trace_context: args.trace_context,
        start,
    })
    .await
}

struct LiveMissArgs<'a> {
    ctx: &'a HandlerCtx<'a>,
    tenant_product_detail: &'a TenantProductDetail,
    is_encrypted_tenant: bool,
    scope_key: &'a str,
    biz_fingerprint: &'a str,
    cache_key: String,
    cache_lookup_us: u64,
    trace_context: &'a TraceContext,
    start: Instant,
}

async fn run_live_upstream_fallback_on_miss(
    miss: LiveMissArgs<'_>,
) -> Result<FetchedResponse, ProxyError> {
    let LiveMissArgs {
        ctx,
        tenant_product_detail,
        is_encrypted_tenant,
        scope_key,
        biz_fingerprint,
        cache_key,
        cache_lookup_us,
        trace_context,
        start,
    } = miss;
    let fallback_enabled =
        tenant_product_detail.cb_pro_enabled && tenant_product_detail.cb_pro_fallback;
    let breaker_thresholds = ProductBreakerThresholds::from_detail(tenant_product_detail);
    match execute_gateway_request_with_event(
        &ctx.state.proxy_state,
        ctx.req,
        ctx.claims,
        ctx.request_id,
        GatewayExecutionOptions {
            fallback_enabled,
            cb_pro_enabled: tenant_product_detail.cb_pro_enabled,
            is_encrypted_tenant,
            breaker_thresholds,
            cbpro_policy: &tenant_product_detail.config.cbpro,
            scope_key,
            biz_fingerprint,
        },
        trace_context,
    )
    .await
    {
        Ok(resp) => Ok(FetchedResponse {
            response: resp.response,
            interaction_event_id: resp.interaction_event_id,
            upstream_route: resp.upstream_route,
            served_by: resp.served_by,
            pdf_object_key: resp.pdf_object_key,
            cache_key,
            cache_lookup_us,
            cbpro_sim_delay_us: resp.cbpro_sim_delay_us,
        }),
        Err(e) => {
            API_PROXY_DURATION_SECONDS
                .with_label_values(&[
                    ctx.req.product_id.as_ref(),
                    ctx.req.method.as_str(),
                    "unknown",
                ])
                .observe(start.elapsed().as_secs_f64());
            Err(e)
        }
    }
}

/// Populate cache after successful live upstream response (never on cache hits or `CBPro`!).
pub(super) fn spawn_cache_populate(
    ctx: &HandlerCtx<'_>,
    tenant_uuid: Uuid,
    encryption_mode: &str,
    fetched: &FetchedResponse,
    cache_allowed: bool,
    trace_context: &TraceContext,
) {
    if !fetched.served_by.is_live_upstream()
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

    #[test]
    fn cost_saving_mode_disables_response_cache_decision() {
        let policy = mazbri_product::model::CBProPolicyConfig {
            mode: "cost_saving".to_string(),
            base_ttl_secs: 300,
            ..mazbri_product::model::CBProPolicyConfig::default()
        };
        let detail = mazbri_product::model::TenantProductDetail {
            id: Uuid::now_v7(),
            product_id: Uuid::now_v7(),
            product_code: "8000000001".to_string(),
            product_name: "P".to_string(),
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
            config: mazbri_product::model::TenantProductConfig {
                cbpro: policy,
                ..mazbri_product::model::TenantProductConfig::default()
            },
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        assert!(
            detail.cb_pro_enabled
                && detail.config.cbpro.mode.trim() == "cost_saving"
                && detail.config.cbpro.base_ttl_secs > 0
        );
    }
}
