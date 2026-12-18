use super::{
    Arc, ChannelAttempt, ChannelRateLimitDecision, ChannelRateLimitRequest, CircuitBreaker,
    CircuitBreakerConfig, Deserialize, Duration, FallbackCallArgs, GATEWAY_UPSTREAM_ATTEMPTS_TOTAL,
    GatewayCandidateChannel, GatewayRequest, MazbriClaims, ProxyError, ProxyState, RetryReason,
    RouteMatchContext, Serialize, TraceContext, Uuid, classify_proxy_result, debug,
    emit_upstream_success_observation, execute_channel_attempt, record_retry, should_switch,
    should_switch_status, spawn_store_fallback_snapshot, try_cbpro_fallback, warn,
};
use mazbri_billing::ServedBy;
use mazbri_core::num::SaturatingFrom;
use mazbri_product::model::CBProPolicyConfig;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct FallbackSnapshot {
    pub(super) status: u16,
    pub(super) data: serde_json::Value,
}

#[derive(Debug, Clone)]
pub(crate) struct UpstreamResponse {
    pub(crate) status: u16,
    pub(crate) body: ProxyBody,
    pub(crate) error: String,
    pub(crate) content_type: Option<String>,
    pub(crate) body_bytes_len: u64,
    /// Full-precision pure upstream wire duration (`upstream_meta.upstream_wire_us` on bypass).
    pub(crate) upstream_wire_duration: Duration,
    /// 上游回的流水号（bypass `upstream_meta.upstream_request_id`）；无则为空。
    pub(crate) upstream_request_id: String,
}

/// Controlled wrapper guaranteeing the inner UTF-8 string is non-empty after `trim_ascii()`
/// and has already been validated as syntactically valid JSON (via `RawValue`, trusted internal
/// `serde_json::to_string`, mTLS Bypass `payload_validated_json`, or AEAD-verified cache entry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValidatedJsonStr(Arc<str>);

impl ValidatedJsonStr {
    #[must_use]
    pub(crate) fn empty_object() -> Self {
        Self(Arc::from("{}"))
    }

    pub(crate) fn try_parse(raw: String) -> Result<Self, String> {
        if !raw.trim_ascii().is_empty()
            && serde_json::from_str::<&serde_json::value::RawValue>(&raw).is_ok()
        {
            Ok(Self(Arc::from(raw)))
        } else {
            Err(raw)
        }
    }

    #[must_use]
    pub(crate) fn from_trusted(raw: impl Into<Arc<str>>) -> Option<Self> {
        let arc: Arc<str> = raw.into();
        (!arc.trim_ascii().is_empty()).then_some(Self(arc))
    }

    #[must_use]
    pub(crate) fn as_str(&self) -> &str {
        self.0.as_ref()
    }
}

#[derive(Debug, Clone)]
pub(crate) enum ProxyBody {
    Empty,
    JsonValue(serde_json::Value),
    JsonRawStr(Arc<str>),
    ValidatedJsonRawStr(ValidatedJsonStr),
    Text(String),
    Binary(Vec<u8>),
}

#[derive(Debug)]
pub(crate) struct ProxyExecutionOutcome {
    pub(crate) response: UpstreamResponse,
    pub(crate) interaction_event_id: Uuid,
    pub(crate) upstream_route: Option<UpstreamRouteMetadata>,
    pub(crate) served_by: ServedBy,
    pub(crate) pdf_object_key: Option<String>,
    pub(crate) cbpro_sim_delay_us: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct UpstreamRouteMetadata {
    pub(crate) supplier_id: Arc<str>,
    pub(crate) supplier_code: Arc<str>,
    pub(crate) channel_id: Arc<str>,
    pub(crate) channel_code: Arc<str>,
    pub(crate) upstream_url: Arc<str>,
    pub(crate) route_template: Arc<str>,
    pub(crate) attempt_order: u32,
    /// adapter name (transparent)
    pub(crate) upstream_mode: Arc<str>,
    /// gRPC 契约 ID（见 `upstream_contract::known_contract_ids`）
    pub(crate) contract_id: Arc<str>,
    /// Channel cost price per upstream call (decimal string).
    pub(crate) cost_price: Arc<str>,
}

/// Build access-route metadata from a matched candidate channel (zero runtime JSON deserialization).
pub(crate) fn upstream_route_from_channel(
    channel: &GatewayCandidateChannel,
    attempt_order: u32,
) -> UpstreamRouteMetadata {
    let (upstream_mode, contract_id) = channel.prepared.mode_and_contract_arc();
    UpstreamRouteMetadata {
        supplier_id: Arc::clone(&channel.supplier_id),
        supplier_code: Arc::clone(&channel.supplier_code),
        channel_id: Arc::clone(&channel.channel_id),
        channel_code: Arc::clone(&channel.channel_code),
        upstream_url: Arc::clone(&channel.supplier_upstream_url),
        route_template: Arc::clone(&channel.path_prefix),
        attempt_order,
        upstream_mode,
        contract_id,
        cost_price: Arc::clone(&channel.cost_price),
    }
}

fn build_route_match_ctx(claims: &MazbriClaims, req: &GatewayRequest) -> RouteMatchContext {
    let client_version = req.headers.as_ref().and_then(|headers| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-api-version"))
            .map(|(_, v)| v.clone())
    });
    RouteMatchContext {
        tenant_id: Arc::clone(&claims.tenant_id),
        product_id: Arc::clone(&req.product_id),
        client_version,
        sticky_tenant: false,
    }
}

/// First matched product route channel (for cache / `CBPro` access logs when no live upstream).
pub(crate) fn match_primary_route_metadata(
    state: &ProxyState,
    claims: &MazbriClaims,
    req: &GatewayRequest,
) -> Option<UpstreamRouteMetadata> {
    let match_ctx = build_route_match_ctx(claims, req);
    let current_engine = state.route_engine.load();
    let candidates = current_engine.match_route(&match_ctx)?;
    candidates
        .first()
        .map(|channel| upstream_route_from_channel(channel, 0))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProductBreakerThresholds {
    pub failure_threshold: i32,
    pub success_threshold: i32,
    pub cooldown_secs: i32,
}

impl ProductBreakerThresholds {
    #[must_use]
    pub(crate) const fn from_detail(detail: &mazbri_product::model::TenantProductDetail) -> Self {
        Self {
            failure_threshold: detail.cb_failure_threshold,
            success_threshold: detail.cb_success_threshold,
            cooldown_secs: detail.cb_cooldown_secs,
        }
    }
}

pub(crate) fn get_or_create_breaker(
    state: &ProxyState,
    product_id: &str,
    channel: &GatewayCandidateChannel,
    thresholds: ProductBreakerThresholds,
) -> Arc<CircuitBreaker> {
    if let Some(breaker) = state.circuit_breakers.get(channel.channel_id.as_ref()) {
        return breaker;
    }
    let cb_cfg = &state.circuit_breaker_config;
    let cb_config = CircuitBreakerConfig {
        failure_threshold: if thresholds.failure_threshold > 0 {
            u64::saturating_from(thresholds.failure_threshold)
        } else {
            u64::from(cb_cfg.failure_threshold)
        },
        success_threshold: if thresholds.success_threshold > 0 {
            u64::saturating_from(thresholds.success_threshold)
        } else {
            u64::from(cb_cfg.success_threshold)
        },
        cooldown_duration: if thresholds.cooldown_secs > 0 {
            Duration::from_secs(u64::saturating_from(thresholds.cooldown_secs))
        } else {
            Duration::from_secs(cb_cfg.cooldown_secs)
        },
        half_open_max_calls: 2,
    };
    let cache_key: Arc<str> = Arc::clone(&channel.channel_id);
    state.circuit_breakers.get_with(cache_key, || {
        let metric_name = format!("channel:{}", channel.channel_id);
        let breaker = Arc::new(CircuitBreaker::new(metric_name, cb_config.clone()));
        debug!(
            channel_id = %channel.channel_id,
            channel_code = %channel.channel_code,
            product_id = %product_id,
            failure_threshold = cb_config.failure_threshold,
            success_threshold = cb_config.success_threshold,
            cooldown_secs = cb_config.cooldown_duration.as_secs(),
            "Created new channel-scoped circuit breaker"
        );
        breaker
    })
}

/// 通道总 QPS 拒绝信息（用于最终 429 文案）。
struct ChannelDenied {
    retry_after_ms: u64,
    channel_code: Arc<str>,
    qps_limit: i32,
    reason: &'static str,
}

impl ChannelDenied {
    fn into_error(self) -> ProxyError {
        let retry_after_secs = self.retry_after_ms.div_ceil(1000).max(1);
        let detail = match self.reason {
            "queue_timeout" => "排队等待超时",
            "queue_full" => "排队已满",
            _ => "请求频率超过通道总限流",
        };
        ProxyError::TooManyRequests {
            message: format!(
                "{detail} (channel={}, qps_limit={}, reason={})",
                self.channel_code, self.qps_limit, self.reason
            ),
            retry_after_secs,
        }
    }
}

/// 非 2xx 且命中 `switch_condition` 时记录失败并返回 `true`。
fn switch_on_status(
    status: u16,
    mode_hint: &str,
    channel: &GatewayCandidateChannel,
    request_id: &str,
) -> bool {
    if (200..300).contains(&status) || !should_switch_status(status, &channel.switch_condition) {
        return false;
    }
    warn!(
        "[{}] Channel {} returned HTTP status {}, switching based on condition.",
        request_id, channel.channel_id, status
    );
    GATEWAY_UPSTREAM_ATTEMPTS_TOTAL
        .with_label_values(&[mode_hint, classify_proxy_result(status, None)])
        .inc();
    record_retry(mode_hint, RetryReason::Switch);
    true
}

/// 记录失败尝试；返回是否按 `switch_condition` 切到下一通道。
fn record_attempt_error(
    e: &ProxyError,
    mode_hint: &str,
    channel: &GatewayCandidateChannel,
) -> bool {
    GATEWAY_UPSTREAM_ATTEMPTS_TOTAL
        .with_label_values(&[mode_hint, classify_attempt_error(e)])
        .inc();
    let switch = should_switch(e, &channel.switch_condition);
    if switch {
        record_retry(mode_hint, RetryReason::Switch);
    }
    switch
}

fn classify_attempt_error(e: &ProxyError) -> &'static str {
    let err_s = e.to_string();
    match e {
        ProxyError::GatewayTimeout(_) => "timeout",
        ProxyError::ServiceUnavailable(_) => "overload",
        ProxyError::TooManyRequests { .. } => "ratelimit",
        ProxyError::Forbidden(_) => "authz",
        ProxyError::UpstreamAuthRejected(_) => "upstream_auth",
        ProxyError::CircuitOpen(_) => "circuit_open",
        ProxyError::BadGateway(_)
            if err_s.contains("contract") || err_s.contains("contract_id") =>
        {
            "config"
        }
        ProxyError::BadRequest(_) if err_s.contains("contract") => "config",
        _ => "upstream_error",
    }
}

/// 跨租户通道总 QPS；调用前已确认 `is_enabled() && channel.qps_limit > 0`。
async fn check_channel_rate_limit(
    state: &ProxyState,
    channel: &GatewayCandidateChannel,
    request_id: &str,
    mark_error_on_deny: bool,
) -> Option<ChannelDenied> {
    let decision = state
        .channel_ratelimiter
        .check(ChannelRateLimitRequest {
            channel_id: Arc::clone(&channel.channel_id),
            channel_code: Arc::clone(&channel.channel_code),
            qps_limit: channel.qps_limit,
            overrides: channel.rate_limit,
        })
        .await;
    match decision {
        ChannelRateLimitDecision::Allow {
            queue_wait_ms,
            mode,
        } => {
            if queue_wait_ms > 0 {
                let span = tracing::info_span!(
                    "check_channel_rate_limit",
                    channel_id = %channel.channel_id,
                    channel_code = %channel.channel_code,
                    queue_wait_ms = i64::try_from(queue_wait_ms).unwrap_or(i64::MAX),
                    mode = %mode,
                );
                let _entered = span.enter();
                debug!(
                    request_id = %request_id,
                    channel_id = %channel.channel_id,
                    channel_code = %channel.channel_code,
                    queue_wait_ms,
                    mode = %mode,
                    "Channel rate limit queue wait completed"
                );
            }
            None
        }
        ChannelRateLimitDecision::Deny {
            retry_after_ms,
            qps_limit,
            channel_id,
            channel_code,
            reason,
            mode,
        } => {
            let span = tracing::info_span!(
                "check_channel_rate_limit",
                channel_id = %channel_id,
                channel_code = %channel_code,
                denied = true,
                retry_after_ms = i64::try_from(retry_after_ms).unwrap_or(i64::MAX),
                mode = %mode,
            );
            let _entered = span.enter();
            if mark_error_on_deny {
                crate::gateway::stage_log::mark_stage_span_failed_with_code(
                    &span,
                    "check_channel_rate_limit",
                    "CHANNEL_RATE_LIMIT_EXCEEDED",
                );
            }
            warn!(
                request_id = %request_id,
                channel_id = %channel_id,
                channel_code = %channel_code,
                qps_limit,
                retry_after_ms,
                reason,
                mode = %mode,
                "Channel total QPS limit denied; trying next candidate if any"
            );
            Some(ChannelDenied {
                retry_after_ms,
                channel_code,
                qps_limit: channel.qps_limit,
                reason,
            })
        }
    }
}

/// Execution options derived from the resolved tenant product and encryption profile.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GatewayExecutionOptions<'a> {
    pub(crate) fallback_enabled: bool,
    pub(crate) cb_pro_enabled: bool,
    pub(crate) is_encrypted_tenant: bool,
    pub(crate) breaker_thresholds: ProductBreakerThresholds,
    pub(crate) cbpro_policy: &'a CBProPolicyConfig,
    pub(crate) scope_key: &'a str,
    pub(crate) biz_fingerprint: &'a str,
}

struct CandidateLoopOutcome {
    outcome: Option<ProxyExecutionOutcome>,
    last_attempted_route: Option<UpstreamRouteMetadata>,
    last_channel_rate_limit: Option<ChannelDenied>,
    saw_non_rate_limit_failure: bool,
}

struct CandidateLoopArgs<'a> {
    state: &'a ProxyState,
    req: &'a GatewayRequest,
    claims: &'a MazbriClaims,
    request_id: &'a str,
    options: GatewayExecutionOptions<'a>,
    interaction_event_id: Uuid,
    trace_context: &'a TraceContext,
}

fn handle_live_channel_success(
    ctx: &CandidateLoopArgs<'_>,
    channel: &GatewayCandidateChannel,
    mode_hint: &str,
    response: UpstreamResponse,
    last_attempted_route: Option<UpstreamRouteMetadata>,
) -> CandidateLoopOutcome {
    if ctx.options.cb_pro_enabled && (200..300).contains(&response.status) {
        emit_upstream_success_observation(
            ctx.state,
            ctx.req,
            ctx.claims,
            ctx.request_id,
            &response,
            ctx.options.biz_fingerprint,
        );
    }
    let use_vault_snapshot_fallback = ctx.state.payload_archive.is_some()
        && ctx.options.cbpro_policy.vault_capture_mode.trim() == "audit_and_cbpro";
    if ctx.options.fallback_enabled && !use_vault_snapshot_fallback {
        spawn_store_fallback_snapshot(
            ctx.state,
            ctx.req,
            ctx.claims,
            ctx.request_id,
            &response,
            ctx.options.is_encrypted_tenant,
        );
    }
    let result = classify_proxy_result(response.status, None);
    GATEWAY_UPSTREAM_ATTEMPTS_TOTAL
        .with_label_values(&[mode_hint, result])
        .inc();
    let _ = channel;
    CandidateLoopOutcome {
        outcome: Some(ProxyExecutionOutcome {
            response,
            interaction_event_id: ctx.interaction_event_id,
            upstream_route: last_attempted_route,
            served_by: ServedBy::Upstream,
            pdf_object_key: None,
            cbpro_sim_delay_us: 0,
        }),
        last_attempted_route: None,
        last_channel_rate_limit: None,
        saw_non_rate_limit_failure: false,
    }
}

async fn run_candidate_channels(
    ctx: CandidateLoopArgs<'_>,
    candidates: &[Arc<GatewayCandidateChannel>],
) -> Result<CandidateLoopOutcome, ProxyError> {
    let CandidateLoopArgs {
        state,
        req,
        claims,
        request_id,
        options,
        interaction_event_id: _,
        trace_context,
    } = ctx;
    let mut saw_non_rate_limit_failure = false;
    let mut last_channel_rate_limit: Option<ChannelDenied> = None;
    let mut last_attempted_route: Option<UpstreamRouteMetadata> = None;
    for (index, channel_arc) in candidates.iter().enumerate() {
        let channel = channel_arc.as_ref();
        last_attempted_route = Some(upstream_route_from_channel(
            channel,
            u32::saturating_from(index + 1),
        ));
        let (mode_hint, _) = channel.prepared.mode_and_contract_hint();

        let has_next_candidate = index + 1 < candidates.len();
        let mark_error_on_deny =
            !has_next_candidate && !saw_non_rate_limit_failure && !options.fallback_enabled;
        if state.channel_ratelimiter.is_enabled()
            && channel.qps_limit > 0
            && let Some(denied) =
                check_channel_rate_limit(state, channel, request_id, mark_error_on_deny).await
        {
            GATEWAY_UPSTREAM_ATTEMPTS_TOTAL
                .with_label_values(&[mode_hint, "ratelimit"])
                .inc();
            last_channel_rate_limit = Some(denied);
            continue;
        }

        let attempt = ChannelAttempt::new(channel, index + 1, options.breaker_thresholds);
        match execute_channel_attempt(state, req, attempt, claims, request_id, trace_context).await
        {
            Ok(response) => {
                if switch_on_status(response.status, mode_hint, channel, request_id) {
                    saw_non_rate_limit_failure = true;
                    continue;
                }
                return Ok(handle_live_channel_success(
                    &ctx,
                    channel,
                    mode_hint,
                    response,
                    last_attempted_route,
                ));
            }
            Err(e) => {
                if !record_attempt_error(&e, mode_hint, channel) {
                    return Err(e);
                }
                saw_non_rate_limit_failure = true;
                warn!(
                    "[{}] Channel {} failed, switching to next candidate. Error: {}",
                    request_id, channel.channel_id, e
                );
            }
        }
    }
    Ok(CandidateLoopOutcome {
        outcome: None,
        last_attempted_route,
        last_channel_rate_limit,
        saw_non_rate_limit_failure,
    })
}

pub(crate) async fn execute_gateway_request_with_event(
    state: &ProxyState,
    req: &GatewayRequest,
    claims: &MazbriClaims,
    request_id: &str,
    options: GatewayExecutionOptions<'_>,
    trace_context: &TraceContext,
) -> Result<ProxyExecutionOutcome, ProxyError> {
    let interaction_event_id = Uuid::now_v7();
    let match_ctx = build_route_match_ctx(claims, req);
    let current_engine = state.route_engine.load_full();
    let Some(candidates) = current_engine.match_route(&match_ctx) else {
        return Err(ProxyError::NotFound(format!(
            "No route found for product: {}",
            req.product_id
        )));
    };
    let primary_route = candidates
        .first()
        .map(|channel| upstream_route_from_channel(channel, 0));
    let loop_out = run_candidate_channels(
        CandidateLoopArgs {
            state,
            req,
            claims,
            request_id,
            options,
            interaction_event_id,
            trace_context,
        },
        &candidates,
    )
    .await?;
    if let Some(outcome) = loop_out.outcome {
        return Ok(outcome);
    }
    finalize_exhausted(ExhaustedContext {
        state,
        req,
        claims,
        request_id,
        fallback_enabled: options.fallback_enabled,
        is_encrypted_tenant: options.is_encrypted_tenant,
        cbpro_policy: options.cbpro_policy,
        scope_key: options.scope_key,
        biz_fingerprint: options.biz_fingerprint,
        interaction_event_id,
        fallback_route: loop_out.last_attempted_route.or(primary_route),
        last_channel_rate_limit: loop_out.last_channel_rate_limit,
        saw_non_rate_limit_failure: loop_out.saw_non_rate_limit_failure,
    })
    .await
}

struct ExhaustedContext<'a> {
    state: &'a ProxyState,
    req: &'a GatewayRequest,
    claims: &'a MazbriClaims,
    request_id: &'a str,
    fallback_enabled: bool,
    is_encrypted_tenant: bool,
    cbpro_policy: &'a CBProPolicyConfig,
    scope_key: &'a str,
    biz_fingerprint: &'a str,
    interaction_event_id: Uuid,
    fallback_route: Option<UpstreamRouteMetadata>,
    last_channel_rate_limit: Option<ChannelDenied>,
    saw_non_rate_limit_failure: bool,
}

async fn finalize_exhausted(
    ctx: ExhaustedContext<'_>,
) -> Result<ProxyExecutionOutcome, ProxyError> {
    let interaction_event_id = ctx.interaction_event_id;
    if ctx.fallback_enabled
        && let Some((snapshot, pdf_object_key, cbpro_sim_delay_us)) =
            try_cbpro_fallback(FallbackCallArgs {
                state: ctx.state,
                req: ctx.req,
                claims: ctx.claims,
                request_id: ctx.request_id,
                failure_kind: "exhausted",
                is_encrypted_tenant: ctx.is_encrypted_tenant,
                policy: ctx.cbpro_policy,
                scope_key: ctx.scope_key,
                biz_fingerprint: ctx.biz_fingerprint,
            })
            .await
    {
        return Ok(ProxyExecutionOutcome {
            response: snapshot,
            interaction_event_id,
            upstream_route: ctx.fallback_route,
            served_by: ServedBy::CbproFallback,
            pdf_object_key,
            cbpro_sim_delay_us,
        });
    }
    if let Some(denied) = ctx.last_channel_rate_limit
        && !ctx.saw_non_rate_limit_failure
    {
        return Err(denied.into_error());
    }
    Err(ProxyError::NoHealthyUpstream(
        "All available channels exhausted".to_string(),
    ))
}
