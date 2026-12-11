use super::{
    Arc, BYPASS_CONTRACT_ID, Duration, GATEWAY_UPSTREAM_CONTRACT_ERRORS_TOTAL,
    GatewayCandidateChannel, GatewayRequest, GatewayRequestBody, HashMap, Instant, MazbriClaims,
    PreparedChannel, ProxyBody, ProxyState, RetryReason, RngExt, TraceContext, UpstreamResponse,
    record_internal_retries, record_retry, record_timeout_if_any, upstream_proto,
};
use mazbri_core::num::SaturatingFrom;

pub(super) async fn execute_http_upstream_request(
    state: &ProxyState,
    req: &GatewayRequest,
    channel: &GatewayCandidateChannel,
    claims: &MazbriClaims,
    attempt: AttemptCtx<'_>,
    trace_context: &TraceContext,
) -> Result<UpstreamResponse, String> {
    match &channel.prepared {
        PreparedChannel::Invalid {
            error,
            unknown_contract_id,
            ..
        } => {
            if let Some(cid) = unknown_contract_id {
                GATEWAY_UPSTREAM_CONTRACT_ERRORS_TOTAL
                    .with_label_values(&[cid.as_ref(), "unknown_contract"])
                    .inc();
            }
            Err(error.to_string())
        }
        PreparedChannel::Transparent {
            adapter,
            timeout_ms,
            supplier_json,
            supplier_hash,
            egress_json,
            egress_hash,
            ..
        } => {
            let span_id = current_attempt_span_id(trace_context);
            let request_id = client_or_trace_request_id(req, trace_context);
            let payload_json = match extract_transparent_payload_json(req.body.as_ref()) {
                Ok(raw) => raw,
                Err(message) => return Ok(invalid_transparent_payload_response(message)),
            };
            let bypass_endpoint = state.services_config.bypass.as_ref().ok_or_else(|| {
                "Bypass service endpoint is not configured in ServicesConfig (transparent upstream requires bypass_url)"
                    .to_string()
            })?;
            let bypass_addr = format!("https://{}", bypass_endpoint.url());
            let target = TransparentInvokeSpec {
                req,
                channel,
                claims,
                trace_context,
                request_id: &request_id,
                span_id: &span_id,
                payload_json,
                timeout_ms: *timeout_ms,
                attempt_order: attempt.attempt_order,
                adapter,
                supplier_json,
                supplier_hash,
                egress_json,
                egress_hash,
            };
            invoke_bypass(state, &bypass_addr, &target, attempt).await
        }
        PreparedChannel::Microservice {
            contract_id,
            timeout_secs,
            ..
        } => {
            let headers = build_microservice_headers(req, trace_context, contract_id);
            let request = upstream_proto::HttpUpstreamRequest {
                product_id: req.product_id.to_string(),
                tenant_id: claims.tenant_id.to_string(),
                path: req.path.clone(),
                method: req.method.clone(),
                query: req.query.clone().unwrap_or_default(),
                headers,
                body: req.body.as_ref().map(proxy_body_to_upstream_body_proto),
                timeout_secs: *timeout_secs,
            };
            execute_plain_request(
                state,
                contract_id,
                &channel.supplier_upstream_url,
                request,
                attempt,
            )
            .await
        }
    }
}

/// 单通道尝试上下文：重试上限 + 指标 `mode` 标签 + 是否允许传输层自动重发。
#[derive(Debug, Clone, Copy)]
pub(super) struct AttemptCtx<'a> {
    pub max_retries: u32,
    pub mode: &'a str,
    /// 本请求内第几个候选渠道（从 1 起），透传给 bypass 访问日志。
    pub attempt_order: u32,
    /// 非幂等且无 `fingerprint` 的写请求在发出后禁止传输层自动重试。
    pub retry_safe: bool,
}

#[must_use]
pub(super) fn is_retry_safe_request(req: &GatewayRequest) -> bool {
    if matches!(
        req.method.trim().to_ascii_uppercase().as_str(),
        "GET" | "HEAD" | "OPTIONS"
    ) {
        return true;
    }
    req.fingerprint
        .as_deref()
        .is_some_and(|fp| !fp.trim().is_empty())
}

struct TransparentInvokeSpec<'a> {
    req: &'a GatewayRequest,
    channel: &'a GatewayCandidateChannel,
    claims: &'a MazbriClaims,
    trace_context: &'a TraceContext,
    request_id: &'a str,
    span_id: &'a str,
    payload_json: &'a str,
    timeout_ms: u64,
    attempt_order: u32,
    adapter: &'a Arc<str>,
    supplier_json: &'a Arc<str>,
    supplier_hash: &'a Arc<str>,
    egress_json: &'a Arc<str>,
    egress_hash: &'a Arc<str>,
}

impl TransparentInvokeSpec<'_> {
    fn build_request_for_slot(&self, force_full: bool) -> upstream_proto::InvokeRequest {
        let _ = self.adapter;
        upstream_proto::InvokeRequest {
            product_id: self.req.product_id.to_string(),
            tenant_id: self.claims.tenant_id.to_string(),
            channel_id: self.channel.channel_id.to_string(),
            request_id: self.request_id.to_string(),
            trace: Some(upstream_proto::TraceContext {
                request_id: self.trace_context.request_id.to_string(),
                trace_id: self.trace_context.trace_id.to_string(),
                span_id: self.span_id.to_string(),
                parent_span_id: self.trace_context.parent_span_id.to_string(),
                sampled: self.trace_context.sampled,
            }),
            timeout_ms: self.timeout_ms,
            payload_json: self.payload_json.to_string(),
            egress_spec_hash: self.egress_hash.to_string(),
            egress_spec_json: if force_full {
                self.egress_json.to_string()
            } else {
                String::new()
            },
            supplier_id: self.channel.supplier_id.to_string(),
            supplier_code: self.channel.supplier_code.to_string(),
            supplier_config_hash: self.supplier_hash.to_string(),
            supplier_config_json: if force_full {
                self.supplier_json.to_string()
            } else {
                String::new()
            },
            attempt_order: self.attempt_order,
            tenant_code: self.claims.tenant_code.to_string(),
            channel_code: self.channel.channel_code.to_string(),
        }
    }
}

fn current_attempt_span_id(trace_context: &TraceContext) -> String {
    mazbri_core::trace_propagation::current_span_context().map_or_else(
        || trace_context.span_id.to_string(),
        |sc| sc.span_id().to_string(),
    )
}

fn client_or_trace_request_id(req: &GatewayRequest, trace_context: &TraceContext) -> String {
    req.headers
        .as_ref()
        .and_then(|h| {
            h.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("x-request-id"))
                .map(|(_, v)| v.clone())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| trace_context.request_id.to_string())
}

fn invalid_transparent_payload_response(message: String) -> UpstreamResponse {
    let body = serde_json::json!({
        "code": "INVALID_PAYLOAD_TYPE",
        "message": message,
    });
    let bytes_len = serde_json::to_vec(&body).map_or(0, |b| b.len() as u64);
    UpstreamResponse {
        status: 400,
        body: ProxyBody::JsonValue(body),
        error: message,
        content_type: Some("application/json".into()),
        body_bytes_len: bytes_len,
        upstream_wire_duration: Duration::ZERO,
        upstream_request_id: String::new(),
    }
}

fn extract_transparent_payload_json(body: Option<&GatewayRequestBody>) -> Result<&str, String> {
    match body {
        Some(b) if b.is_json_object() => Ok(b.as_raw_json_str()),
        None => Ok("{}"),
        Some(_) => Err(
            "transparent 免代码路径只接受 JSON 对象 body（XML/form/protobuf 由 bypass 组包）"
                .into(),
        ),
    }
}

fn build_microservice_headers(
    req: &GatewayRequest,
    trace_context: &TraceContext,
    contract_id: &str,
) -> HashMap<String, String> {
    let mut headers = sanitize_microservice_client_headers(req.headers.clone().unwrap_or_default());
    trace_context.write_propagate_headers(&mut headers);
    if let Some(span_context) = mazbri_core::trace_propagation::current_span_context() {
        headers.insert(
            "traceparent".to_string(),
            mazbri_core::trace_spans::traceparent_of(&span_context),
        );
        headers.insert("x-span-id".to_string(), span_context.span_id().to_string());
    }
    headers.insert(
        "x-mazbri-upstream-mode".to_string(),
        "microservice".to_string(),
    );
    headers.insert("x-mazbri-contract-id".to_string(), contract_id.to_string());
    headers
}

/// 指数退避 + 抖动；返回 `false` 表示重试次数已用尽。
async fn backoff_before_retry(attempt: &mut u32, max_retries: u32) -> bool {
    if *attempt >= max_retries {
        return false;
    }
    let cap = 100u64 * 2u64.pow(*attempt);
    let delay_ms = rand::rng().random_range(0..=cap);
    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    *attempt += 1;
    true
}

async fn invoke_bypass(
    state: &ProxyState,
    bypass_addr: &str,
    target: &TransparentInvokeSpec<'_>,
    ctx: AttemptCtx<'_>,
) -> Result<UpstreamResponse, String> {
    let mut attempt = 0u32;
    let mut forced_full_config = false;
    let mut slot = state
        .upstream_http2_pool
        .pick_slot(BYPASS_CONTRACT_ID, bypass_addr)
        .await
        .map_err(|e| format!("upstream HTTP/2 request failed: {e}"))?;

    loop {
        // 正常单次路径乐观只发配置 Hash，零全量 JSON 传输；命中 CONFIG_CACHE_MISS 时在同槽原地单次补发。
        let request = target.build_request_for_slot(forced_full_config);
        let response = state
            .upstream_http2_pool
            .execute_invoke_on_slot(&slot, BYPASS_CONTRACT_ID, bypass_addr, request)
            .await;
        if let Ok(ref response) = response {
            record_internal_retries(ctx.mode, response.internal_retries, &response.retry_reasons);
            crate::gateway::retry_ledger::note_upstream_wire(upstream_wire_duration_of(
                response.upstream_meta.as_ref(),
            ));
        }
        match response {
            Ok(response) if !response.success => {
                let error = if response.error.is_empty() {
                    "upstream request failed".to_string()
                } else {
                    response.error
                };
                if !forced_full_config && error.contains("CONFIG_CACHE_MISS") {
                    forced_full_config = true;
                    record_retry(ctx.mode, RetryReason::ConfigCacheMiss);
                    continue;
                }
                record_timeout_if_any(ctx.mode, &error);
                return Err(error);
            }
            Ok(response) => {
                return Ok(invoke_response_to_upstream(response));
            }
            Err(error) => {
                record_timeout_if_any(ctx.mode, &error.to_string());
                if ctx.retry_safe && backoff_before_retry(&mut attempt, ctx.max_retries).await {
                    tracing::info!(
                        target: mazbri_core::trace_spans::SPAN_EVENT_TARGET,
                        retry = attempt,
                        error = %error,
                        "upstream.transport_retry"
                    );
                    record_retry(ctx.mode, RetryReason::Transport);
                    slot = state
                        .upstream_http2_pool
                        .pick_slot(BYPASS_CONTRACT_ID, bypass_addr)
                        .await
                        .map_err(|e| format!("upstream HTTP/2 request failed: {e}"))?;
                    continue;
                }
                return Err(format!("upstream HTTP/2 request failed: {error}"));
            }
        }
    }
}

fn upstream_request_id_of(meta: Option<&upstream_proto::InvokeUpstreamMeta>) -> String {
    meta.map_or_default(|m| m.upstream_request_id.clone())
}

fn upstream_wire_duration_of(meta: Option<&upstream_proto::InvokeUpstreamMeta>) -> Duration {
    let Some(m) = meta else {
        return Duration::ZERO;
    };
    if m.upstream_wire_us > 0 {
        Duration::from_micros(m.upstream_wire_us)
    } else {
        Duration::from_millis(m.upstream_wire_ms)
    }
}

fn invoke_response_to_upstream(response: upstream_proto::InvokeResponse) -> UpstreamResponse {
    let meta = response.upstream_meta.as_ref();
    let upstream_request_id = upstream_request_id_of(meta);
    let wire_duration = upstream_wire_duration_of(meta);

    if let Some(biz) = response.biz_error {
        let fallback = || {
            serde_json::json!({
                "code": biz.code,
                "message": biz.message,
            })
        };
        let body = if biz.details_json.is_empty() {
            fallback()
        } else {
            serde_json::from_str(&biz.details_json).unwrap_or_else(|_| fallback())
        };
        let status = if biz.code == "PAYLOAD_TOO_LARGE" {
            413
        } else {
            400
        };
        let bytes_len = serde_json::to_vec(&body).map_or(0, |b| b.len() as u64);
        return UpstreamResponse {
            status,
            body: ProxyBody::JsonValue(body),
            error: biz.message,
            content_type: Some("application/json".into()),
            body_bytes_len: bytes_len,
            upstream_wire_duration: wire_duration,
            upstream_request_id,
        };
    }

    let status = meta
        .map(|m| u16::saturating_from(m.status))
        .filter(|s| *s > 0)
        .unwrap_or(200);
    let body_bytes_len = response.payload_json.len() as u64;
    let body = if response.payload_json.is_empty() {
        ProxyBody::ValidatedJsonRawStr(super::ValidatedJsonStr::empty_object())
    } else if meta.is_some_and(|m| m.payload_validated_json)
        && let Some(validated) =
            super::ValidatedJsonStr::from_trusted(response.payload_json.as_str())
    {
        ProxyBody::ValidatedJsonRawStr(validated)
    } else {
        match super::ValidatedJsonStr::try_parse(response.payload_json) {
            Ok(validated) => ProxyBody::ValidatedJsonRawStr(validated),
            Err(raw) => ProxyBody::JsonValue(serde_json::Value::String(raw)),
        }
    };

    UpstreamResponse {
        status,
        body,
        error: String::new(),
        content_type: Some("application/json".into()),
        body_bytes_len,
        upstream_wire_duration: wire_duration,
        upstream_request_id,
    }
}

async fn execute_plain_request(
    state: &ProxyState,
    contract_id: &str,
    addr: &str,
    request: upstream_proto::HttpUpstreamRequest,
    ctx: AttemptCtx<'_>,
) -> Result<UpstreamResponse, String> {
    let mut attempt = 0u32;
    let mut next_request = Some(request.clone());
    loop {
        let req_to_send = next_request.take().unwrap_or_else(|| request.clone());
        let call_started = Instant::now();
        let response = state
            .upstream_http2_pool
            .execute_request(contract_id, addr, req_to_send)
            .await;
        let wire_duration = call_started.elapsed();
        crate::gateway::retry_ledger::note_upstream_wire(wire_duration);
        match response {
            Ok(response) => {
                if !response.success {
                    let error = if response.error.is_empty() {
                        "upstream request failed".to_string()
                    } else {
                        response.error
                    };
                    record_timeout_if_any(ctx.mode, &error);
                    return Err(error);
                }
                let data = response
                    .data
                    .ok_or_else(|| "http upstream response missing data".to_string())?;
                let body = map_proto_upstream_body(data.body.unwrap_or_default());
                let content_type = data.headers.get("content-type").cloned();
                return Ok(UpstreamResponse {
                    status: u16::saturating_from(data.status),
                    body,
                    error: String::new(),
                    content_type,
                    body_bytes_len: data.body_bytes_len,
                    upstream_wire_duration: wire_duration,
                    upstream_request_id: String::new(),
                });
            }
            Err(error) => {
                record_timeout_if_any(ctx.mode, &error.to_string());
                if ctx.retry_safe && backoff_before_retry(&mut attempt, ctx.max_retries).await {
                    tracing::info!(
                        target: mazbri_core::trace_spans::SPAN_EVENT_TARGET,
                        retry = attempt,
                        error = %error,
                        "upstream.transport_retry"
                    );
                    record_retry(ctx.mode, RetryReason::Transport);
                    continue;
                }
                return Err(format!("upstream HTTP/2 request failed: {error}"));
            }
        }
    }
}

pub(super) fn map_proto_upstream_body(body: upstream_proto::UpstreamResponseBody) -> ProxyBody {
    match body.kind {
        Some(upstream_proto::upstream_response_body::Kind::JsonValue(value)) => {
            match super::ValidatedJsonStr::try_parse(value) {
                Ok(validated) => ProxyBody::ValidatedJsonRawStr(validated),
                Err(raw) => ProxyBody::JsonValue(serde_json::Value::String(raw)),
            }
        }
        Some(upstream_proto::upstream_response_body::Kind::JsonRaw(raw)) => {
            ProxyBody::JsonRaw(Arc::from(raw.into_boxed_slice()))
        }
        Some(upstream_proto::upstream_response_body::Kind::Text(text)) => ProxyBody::Text(text),
        Some(upstream_proto::upstream_response_body::Kind::Binary(binary)) => {
            ProxyBody::Binary(binary.bytes)
        }
        None => ProxyBody::Empty,
    }
}

pub(super) fn proxy_body_to_upstream_body_proto(
    body: &GatewayRequestBody,
) -> upstream_proto::UpstreamBody {
    upstream_proto::UpstreamBody {
        kind: Some(upstream_proto::upstream_body::Kind::Json(
            body.as_raw_json_str().to_string(),
        )),
    }
}

fn sanitize_microservice_client_headers(
    headers: HashMap<String, String>,
) -> HashMap<String, String> {
    let connection_tokens: Vec<String> = headers
        .iter()
        .filter(|(k, _)| k.trim().eq_ignore_ascii_case("connection"))
        .flat_map(|(_, v)| v.split(','))
        .map(|tok| tok.trim().to_ascii_lowercase())
        .filter(|tok| !tok.is_empty())
        .collect();
    headers
        .into_iter()
        .filter(|(key, _)| {
            let trimmed = key.trim();
            !is_client_ip_header(trimmed)
                && !is_forbidden_microservice_client_header(trimmed)
                && !connection_tokens
                    .iter()
                    .any(|tok| trimmed.eq_ignore_ascii_case(tok))
        })
        .collect()
}

fn is_forbidden_microservice_client_header(header_name: &str) -> bool {
    const BLOCKED: &[&str] = &[
        "host",
        "traceparent",
        "tracestate",
        "x-span-id",
        "x-parent-span-id",
        "x-request-id",
        "x-trace-id",
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ];
    if header_name.starts_with(':') {
        return true;
    }
    if header_name.len() >= 9 && header_name[..9].eq_ignore_ascii_case("x-mazbri-") {
        return true;
    }
    BLOCKED
        .iter()
        .any(|blocked| header_name.eq_ignore_ascii_case(blocked))
}

pub(super) fn is_client_ip_header(header_name: &str) -> bool {
    const BLOCKED: &[&str] = &[
        "forwarded",
        "forwarded-for",
        "x-client-ip",
        "x-cluster-client-ip",
        "x-forwarded",
        "x-forwarded-for",
        "x-forwarded-client-ip",
        "x-forwarded-for-original",
        "x-original-forwarded-for",
        "x-proxy-user-ip",
        "x-real-ip",
        "x-remote-ip",
        "true-client-ip",
        "cf-connecting-ip",
        "fastly-client-ip",
    ];
    BLOCKED
        .iter()
        .any(|blocked| header_name.eq_ignore_ascii_case(blocked))
}

#[cfg(test)]
mod internal_retries_tests {
    use super::{
        Duration, ProxyBody, RetryReason, invoke_response_to_upstream, record_internal_retries,
        record_retry, upstream_proto,
    };
    use crate::gateway::retry_ledger::scope_retry_ledger;

    #[tokio::test]
    async fn bypass_internal_retries_land_in_request_ledger() {
        let ((), ledger) = scope_retry_ledger(async {
            record_internal_retries("transparent", 1, &["auth_rejected:jsonrpc_code".into()]);
            record_retry("transparent", RetryReason::ConfigCacheMiss);
        })
        .await;
        assert_eq!(
            ledger.reasons(),
            vec!["auth_rejected:jsonrpc_code", "config_cache_miss"]
        );
    }

    #[test]
    fn invoke_response_to_upstream_preserves_raw_json_and_wire_us() {
        let resp = upstream_proto::InvokeResponse {
            success: true,
            error: String::new(),
            biz_error: None,
            payload_json: r#"{"hello":"world"}"#.into(),
            upstream_meta: Some(upstream_proto::InvokeUpstreamMeta {
                status: 201,
                upstream_wire_ms: 0,
                upstream_wire_us: 750,
                upstream_request_id: "up-1".into(),
                ..Default::default()
            }),
            internal_retries: 0,
            retry_reasons: Vec::new(),
        };
        let upstream = invoke_response_to_upstream(resp);
        assert_eq!(upstream.status, 201);
        assert_eq!(upstream.upstream_wire_duration, Duration::from_micros(750));
        assert_eq!(upstream.upstream_request_id, "up-1");
        match upstream.body {
            ProxyBody::ValidatedJsonRawStr(s) => assert_eq!(s.as_str(), r#"{"hello":"world"}"#),
            other => panic!("expected ValidatedJsonRawStr, got {other:?}"),
        }
    }

    #[test]
    fn non_idempotent_keyless_requests_do_not_auto_retry() {
        use super::{GatewayRequest, is_retry_safe_request};
        let get_req: GatewayRequest =
            serde_json::from_str(r#"{"product_id":"8000000001","path":"/v1","method":"GET"}"#)
                .unwrap();
        let post_no_fp: GatewayRequest =
            serde_json::from_str(r#"{"product_id":"8000000001","path":"/v1","method":"POST"}"#)
                .unwrap();
        let post_with_fp: GatewayRequest = serde_json::from_str(
            r#"{"product_id":"8000000001","path":"/v1","method":"POST","fingerprint":"fp-1"}"#,
        )
        .unwrap();
        assert!(is_retry_safe_request(&get_req));
        assert!(!is_retry_safe_request(&post_no_fp));
        assert!(is_retry_safe_request(&post_with_fp));
    }

    #[test]
    fn microservice_headers_strip_internal_trace_hop_by_hop_and_pseudo_headers() {
        let req: super::GatewayRequest = serde_json::from_str(
            r#"{
                "product_id":"p1",
                "path":"/v1",
                "method":"POST",
                "headers":{
                    "X-Mazbri-Tenant-Id":"spoof",
                    "x-mazbri-contract-id":"evil",
                    "Host":"evil.internal",
                    "TraceParent":"00-bad-bad-01",
                    "TraceState":"vendor=spoof",
                    "X-Span-Id":"spoof-span",
                    "X-Request-Id":"spoof-req",
                    "X-Trace-Id":"spoof-trace",
                    "Connection":"keep-alive, X-Custom-Hop",
                    "X-Custom-Hop":"drop-me",
                    "Transfer-Encoding":"chunked",
                    ":authority":"evil",
                    "X-Forwarded-For":"1.2.3.4",
                    "X-Api-Version":"v2"
                }
            }"#,
        )
        .unwrap();
        let trace = super::TraceContext {
            request_id: super::Arc::from("req-real"),
            ..super::TraceContext::current()
        };
        let out = super::build_microservice_headers(&req, &trace, "HTTP-CUSTOM");
        assert_eq!(out.get("X-Api-Version").map(String::as_str), Some("v2"));
        assert_eq!(
            out.get("x-mazbri-contract-id").map(String::as_str),
            Some("HTTP-CUSTOM")
        );
        assert_eq!(
            out.get("x-mazbri-upstream-mode").map(String::as_str),
            Some("microservice")
        );
        assert_eq!(
            out.get("x-request-id").map(String::as_str),
            Some("req-real")
        );
        for forbidden in [
            "X-Mazbri-Tenant-Id",
            "Host",
            "TraceParent",
            "TraceState",
            "X-Span-Id",
            "X-Request-Id",
            "X-Trace-Id",
            "Connection",
            "X-Custom-Hop",
            "Transfer-Encoding",
            ":authority",
            "X-Forwarded-For",
        ] {
            assert!(
                !out.contains_key(forbidden),
                "header must be stripped: {forbidden}"
            );
        }
    }

    #[test]
    fn invoke_response_maps_payload_too_large_to_413_and_other_biz_to_400() {
        let make_biz_resp = |code: &str, msg: &str| upstream_proto::InvokeResponse {
            success: true,
            error: String::new(),
            biz_error: Some(upstream_proto::InvokeBizError {
                code: code.into(),
                message: msg.into(),
                details_json: String::new(),
            }),
            payload_json: String::new(),
            upstream_meta: Some(upstream_proto::InvokeUpstreamMeta {
                status: 0,
                ..Default::default()
            }),
            internal_retries: 0,
            retry_reasons: Vec::new(),
        };

        let r413 = invoke_response_to_upstream(make_biz_resp("PAYLOAD_TOO_LARGE", "exceeds 1 MiB"));
        assert_eq!(r413.status, 413);
        match r413.body {
            ProxyBody::JsonValue(v) => {
                assert_eq!(v["code"], "PAYLOAD_TOO_LARGE");
                assert_eq!(v["message"], "exceeds 1 MiB");
            }
            other => panic!("expected JsonValue, got {other:?}"),
        }

        let r_inv =
            invoke_response_to_upstream(make_biz_resp("INVALID_MULTIPART_PAYLOAD", "bad base64"));
        assert_eq!(r_inv.status, 400);

        let r_biz = invoke_response_to_upstream(make_biz_resp("UPSTREAM_BIZ", "not matched"));
        assert_eq!(r_biz.status, 400);
    }

    #[test]
    fn transparent_non_object_payload_returns_400_without_breaker_error() {
        let req_arr: super::GatewayRequest = serde_json::from_str(
            r#"{"product_id":"p1","path":"/v1","method":"POST","body":[1,2,3]}"#,
        )
        .unwrap();
        let err_msg = super::extract_transparent_payload_json(req_arr.body.as_ref())
            .expect_err("array must be rejected for transparent channel");
        let resp = super::invalid_transparent_payload_response(err_msg);
        assert_eq!(resp.status, 400);
        match resp.body {
            ProxyBody::JsonValue(v) => {
                assert_eq!(v["code"], "INVALID_PAYLOAD_TYPE");
                assert!(v["message"].as_str().is_some_and(|s| !s.is_empty()));
            }
            other => panic!("expected JsonValue, got {other:?}"),
        }

        let req_obj: super::GatewayRequest = serde_json::from_str(
            r#"{"product_id":"p1","path":"/v1","method":"POST","body":{"k":"v"}}"#,
        )
        .unwrap();
        assert_eq!(
            super::extract_transparent_payload_json(req_obj.body.as_ref()).unwrap(),
            r#"{"k":"v"}"#
        );
    }
}
