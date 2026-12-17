//! Closed adapter set. Each adapter maps tenant JSON → upstream wire → tenant JSON.

mod crypto_wire;
mod graphql;
pub(crate) mod grpc;
mod http_envelope;
mod http_json;
mod job_poll;
mod jsonrpc;
pub(crate) mod multipart;
mod sign_form;
mod soap_xml;
pub(crate) mod ws_unary;

use mazbri_core::{AdapterKind, AuthInvalidationSpec, ChannelEgressSpec, WRAP_METHOD_BIZ_CONTENT};
use reqwest::Client;
use std::collections::HashMap;
use std::time::Duration;

use crate::auth::AppliedAuth;
use crate::http_call::{HttpCall, auth_only_response, send_http_with_digest_timed};
use crate::types::{
    AuthRejectTrigger, AuthRejection, BizError, ExecuteError, ExecuteMode, InvokeInput,
    OutboundResponse, WireClock,
};
use mazbri_core::json_path::extract_by_path;
use mazbri_core::net::ssrf::SsrfChecker;

pub struct AdapterCtx<'a> {
    pub client: &'a Client,
    pub h2c_client: &'a Client,
    pub ssrf: &'a SsrfChecker,
    pub input: &'a InvokeInput,
    pub base_url: &'a str,
    pub auth: &'a AppliedAuth,
    pub timeout: Duration,
    /// 与 bypass / mgmt 共用的 `ws_unary` 连接池（无 unpooled 回退）。
    pub ws_pool: &'a crate::ws_pool::WsPool,
    /// 解析后的流水线密钥（bypass 注入或凭证映射）。
    pub pipeline_keys: &'a crate::crypto_pipeline::PipelineKeys,
    /// 算法注册表（与 Profile 校验 / pipeline 共用）。
    pub registry: &'a mazbri_crypto::AlgorithmRegistry,
    /// 本渠道生效的认证失效规则（渠道 → 供应商 → 默认 401）。
    pub invalidation: &'a AuthInvalidationSpec,
    /// 复用的 WS 连接回复前断开时换新连接重试所用的预算；`None` 表示不重试。
    pub ws_stale_retry: Option<&'a crate::retry_budget::RetryBudget>,
    /// 内部事件观测者。
    pub observer: &'a dyn crate::observe::RuntimeObserver,
    /// 本次 invoke 的内部重试记录。
    pub retry_log: &'a crate::observe::RetryLog,
    /// 本次 invoke 全部外部网络 I/O 耗时累加器。
    pub wire_clock: &'a WireClock,
}

impl AdapterCtx<'_> {
    /// 状态码命中认证失效规则：适配器不解析响应体，原样返回交给统一检测。
    pub(crate) fn is_reject_status(&self, status: u16) -> bool {
        self.invalidation.http_status.contains(&status)
    }

    /// 是否需要保留 `serde_json::Value` 详细阶段快照（非生产模式或显式开启 `collect_trace`）。
    pub(crate) fn trace_enabled(&self) -> bool {
        self.input.options.collect_trace || !matches!(self.input.mode, ExecuteMode::Production)
    }

    /// 统一检测是否仍需读取原始 `response.body`（如配置了 `body_match` 认证失效规则）。
    pub(crate) fn needs_raw_body_for_invalidation(&self) -> bool {
        self.auth.token.is_some() && !self.invalidation.body_match.is_empty()
    }
}

pub struct AdapterOutcome {
    pub response: OutboundResponse,
    pub payload: serde_json::Value,
    /// 生产直通模式下的已校验原始 JSON 字符串（非 `None` 时优先直传，省去二次序列化）。
    pub raw_payload_json: Option<String>,
    pub biz_error: Option<BizError>,
    /// 按认证失效规则判定的「认证被拒」；由 [`invoke_adapter`] 统一填写（WS 回复前关闭由适配器填写）。
    pub auth_rejection: Option<AuthRejection>,
}

impl AdapterOutcome {
    /// 命中失效状态码时的原样结果：不解析响应体，交给统一检测判定。
    pub(crate) fn raw(response: OutboundResponse) -> Self {
        Self {
            response,
            payload: serde_json::Value::Null,
            raw_payload_json: None,
            biz_error: None,
            auth_rejection: None,
        }
    }
}

/// 本渠道生效的认证失效规则：渠道 `egress.auth.invalidation` 优先；未声明时取供应商
/// `auth_flow.invalidation`（启用时，按适配器裁剪）；都没有时为默认规则（仅 HTTP 401）。
#[must_use]
pub fn effective_invalidation(input: &InvokeInput) -> AuthInvalidationSpec {
    if let Some(inv) = input
        .spec
        .auth
        .as_ref()
        .and_then(|a| a.invalidation.clone())
    {
        return inv;
    }
    let supplier = input
        .config
        .as_ref()
        .and_then(|c| c.auth_flow.as_ref())
        .filter(|f| f.enabled)
        .and_then(|f| f.invalidation.clone());
    match (supplier, input.spec.adapter_kind()) {
        (Some(inv), Ok(kind)) => inv.for_adapter(kind),
        (Some(inv), Err(_)) => inv,
        (None, _) => AuthInvalidationSpec::default(),
    }
}

/// 按规则判定认证被拒。只有带令牌（换票 / JWT）的请求才判定：静态凭据被拒时换票也解决不了。
pub(crate) fn detect_auth_rejection(
    rules: &AuthInvalidationSpec,
    kind: AdapterKind,
    outcome: &AdapterOutcome,
    token: Option<&str>,
) -> Option<AuthRejection> {
    let token = token?;
    let hit = |trigger| {
        Some(AuthRejection {
            trigger,
            token: token.to_string(),
        })
    };
    let status = outcome.response.status;
    if status == 0 {
        return None;
    }
    if rules.http_status.contains(&status) {
        return hit(AuthRejectTrigger::HttpStatus(status));
    }
    if kind == AdapterKind::Grpc
        && rules.http_status.contains(&401)
        && outcome
            .biz_error
            .as_ref()
            .is_some_and(|b| b.code == "UNAUTHORIZED")
    {
        return hit(AuthRejectTrigger::HttpStatus(401));
    }
    if kind == AdapterKind::Jsonrpc
        && let Some(code) = outcome
            .biz_error
            .as_ref()
            .and_then(|b| b.details.as_ref())
            .and_then(|d| d.get("code"))
            .and_then(serde_json::Value::as_i64)
        && rules.jsonrpc_codes.contains(&code)
    {
        return hit(AuthRejectTrigger::JsonRpcCode(code));
    }
    if !rules.body_match.is_empty()
        && let Ok(json) = serde_json::from_slice::<serde_json::Value>(&outcome.response.body)
        && rules
            .body_match
            .iter()
            .any(|r| extract_by_path(&json, &r.path).is_some_and(|v| r.equals.contains(&v)))
    {
        return hit(AuthRejectTrigger::BodyMatch);
    }
    None
}

/// Auth headers first; spec `request.headers` fill missing keys (`or_insert`).
/// Content-Type override is applied afterwards via `apply_json_content_type_override`.
pub(crate) fn merge_request_headers(
    auth: &AppliedAuth,
    spec: &ChannelEgressSpec,
) -> HashMap<String, String> {
    let mut headers = auth.headers.clone();
    if let Some(ref spec_h) = spec.request.headers {
        for (k, v) in spec_h {
            headers.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    headers
}

pub(crate) fn strip_content_type(headers: &mut HashMap<String, String>) {
    headers.retain(|k, _| !k.eq_ignore_ascii_case("content-type"));
}

/// Insert `spec.request.content_type` over any existing Content-Type (JSON encoding only).
pub(crate) fn apply_json_content_type_override(
    headers: &mut HashMap<String, String>,
    spec: &ChannelEgressSpec,
) {
    let Some(ct) = spec
        .request
        .content_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    strip_content_type(headers);
    headers.insert("Content-Type".into(), ct.to_string());
}

/// Form encoding ignores Override; wire MIME is always urlencoded.
pub(crate) fn force_urlencoded_content_type(headers: &mut HashMap<String, String>) {
    strip_content_type(headers);
    headers.insert(
        "Content-Type".into(),
        "application/x-www-form-urlencoded".into(),
    );
}

/// Auth query first; spec `request.query` appended after.
pub(crate) fn merge_request_query(
    auth: &AppliedAuth,
    spec: &ChannelEgressSpec,
) -> Vec<(String, String)> {
    let mut query = auth.query.clone();
    if let Some(ref spec_q) = spec.request.query {
        for (k, v) in spec_q {
            query.push((k.clone(), v.clone()));
        }
    }
    query
}

pub async fn dispatch_http(
    ctx: &AdapterCtx<'_>,
    mut call: HttpCall<'_>,
) -> Result<OutboundResponse, ExecuteError> {
    crate::http_call::inject_correlation(&mut call.headers, &ctx.input.request_id);
    let kind = ctx
        .input
        .spec
        .adapter_kind()
        .map_err(|e| ExecuteError::SpecInvalid(e.to_string()))?;
    crate::auth::apply_request_signature(&mut call, kind, &ctx.input.spec, &ctx.input.credentials)?;
    if matches!(ctx.input.mode, ExecuteMode::AuthOnly) {
        return Ok(auth_only_response(&call));
    }
    let digest = crate::auth::digest_attempt_from(&ctx.input.spec, &ctx.input.credentials);
    send_http_with_digest_timed(ctx.client, ctx.ssrf, call, digest, Some(ctx.wire_clock)).await
}

/// 判断是否无需对响应 JSON 做 `ok` 断言或 `unwrap` 路径提取，可走原始 JSON 透传。
#[inline]
pub(crate) fn can_passthrough_raw_json(ctx: &AdapterCtx<'_>, spec: &ChannelEgressSpec) -> bool {
    !ctx.trace_enabled()
        && spec
            .response
            .as_ref()
            .is_none_or(|r| r.ok.is_none() && r.unwrap.is_none())
}

/// 对原始字节流尝试零 DOM 语法校验并提取 JSON 文本；非合法 JSON 时返回 `None`。
pub(crate) fn try_take_valid_raw_json(
    response: &mut OutboundResponse,
    keep_body_copy: bool,
) -> Option<String> {
    let raw = serde_json::from_slice::<&serde_json::value::RawValue>(&response.body).ok()?;
    if keep_body_copy {
        Some(raw.get().to_owned())
    } else {
        let bytes = std::mem::take(&mut response.body);
        String::from_utf8(bytes).ok()
    }
}

pub async fn invoke_adapter(
    ctx: &AdapterCtx<'_>,
    kind: AdapterKind,
) -> Result<AdapterOutcome, ExecuteError> {
    let mut outcome = dispatch_adapter(ctx, kind).await?;
    if outcome.auth_rejection.is_none() {
        outcome.auth_rejection =
            detect_auth_rejection(ctx.invalidation, kind, &outcome, ctx.auth.token.as_deref());
    }
    Ok(outcome)
}

async fn dispatch_adapter(
    ctx: &AdapterCtx<'_>,
    kind: AdapterKind,
) -> Result<AdapterOutcome, ExecuteError> {
    match kind {
        AdapterKind::HttpJson => http_json::invoke(ctx).await,
        AdapterKind::HttpEnvelope => http_envelope::invoke(ctx).await,
        AdapterKind::SignForm => sign_form::invoke(ctx).await,
        AdapterKind::Jsonrpc => jsonrpc::invoke(ctx).await,
        AdapterKind::Graphql => graphql::invoke(ctx).await,
        AdapterKind::Grpc => grpc::invoke(ctx).await,
        AdapterKind::SoapXml => soap_xml::invoke(ctx).await,
        // 连接池借还 + 收发重试的状态机较大，装箱避免撑大所有适配器共用的 future。
        AdapterKind::WsUnary => Box::pin(ws_unary::invoke(ctx)).await,
        AdapterKind::JobPoll => job_poll::invoke(ctx).await,
    }
}

pub fn require_object(
    payload: &serde_json::Value,
) -> Result<&serde_json::Map<String, serde_json::Value>, ExecuteError> {
    payload
        .as_object()
        .ok_or_else(|| ExecuteError::SpecInvalid("tenant payload_json 必须是 JSON 对象".into()))
}

pub fn wrap_method_biz(operation: &str, payload: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "method": operation,
        "biz_content": payload,
    })
}

pub fn wrap_by_name(
    spec: &ChannelEgressSpec,
    payload: &serde_json::Value,
) -> Result<serde_json::Value, ExecuteError> {
    let wrap = spec.wrap_name();
    match wrap {
        WRAP_METHOD_BIZ_CONTENT => {
            let op = spec.operation.as_deref().unwrap_or("");
            Ok(wrap_method_biz(op, payload))
        }
        "none" => Ok(payload.clone()),
        other => Err(ExecuteError::SpecInvalid(format!("unknown wrap '{other}'"))),
    }
}

pub fn apply_ok_and_unwrap(
    raw: &serde_json::Value,
    spec: &ChannelEgressSpec,
) -> Result<(serde_json::Value, Option<BizError>), ExecuteError> {
    if let Some(ref resp) = spec.response {
        if let Some(ref ok) = resp.ok {
            let got = extract_by_path(raw, &ok.path);
            let matches = got.as_ref().is_some_and(|v| json_eq(v, &ok.eq));
            if !matches {
                let message = got
                    .as_ref()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_else(|| "upstream business not ok".into());
                return Ok((
                    raw.clone(),
                    Some(BizError {
                        code: "UPSTREAM_BIZ".into(),
                        message,
                        details: Some(raw.clone()),
                    }),
                ));
            }
        }
        if let Some(ref path) = resp.unwrap {
            if let Some(inner) = extract_by_path(raw, path) {
                return Ok((inner, None));
            }
            return Err(ExecuteError::AdapterFailed(format!(
                "response.unwrap path not found: {path}"
            )));
        }
    }
    Ok((raw.clone(), None))
}

fn json_eq(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    if a == b {
        return true;
    }
    match (a, b) {
        (serde_json::Value::Number(x), serde_json::Value::Number(y)) => x.as_f64() == y.as_f64(),
        (serde_json::Value::String(s), serde_json::Value::Number(n)) => {
            s.parse::<f64>().ok() == n.as_f64()
        }
        (serde_json::Value::Number(n), serde_json::Value::String(s)) => {
            n.as_f64() == s.parse::<f64>().ok()
        }
        _ => false,
    }
}

pub fn parse_json_body(bytes: &[u8]) -> Result<serde_json::Value, ExecuteError> {
    serde_json::from_slice(bytes)
        .map_err(|e| ExecuteError::AdapterFailed(format!("upstream body is not JSON: {e}")))
}

pub fn map_jsonrpc_error(err: &serde_json::Value) -> BizError {
    let code = err
        .get("code")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(-32603);
    let message = err
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("jsonrpc error")
        .to_string();
    let mapped = match code {
        -32600 | -32602 | -32700 => "INVALID_PARAMETER",
        -32601 => "NOT_FOUND",
        -32001 | -32003 => "FORBIDDEN",
        -32002 => "UNAUTHORIZED",
        _ => "UPSTREAM_BIZ",
    };
    BizError {
        code: mapped.into(),
        message,
        details: Some(err.clone()),
    }
}

pub fn require_artifact(input: &InvokeInput) -> Result<&[u8], ExecuteError> {
    input
        .artifact_bytes
        .as_deref()
        .filter(|b| !b.is_empty())
        .ok_or_else(|| ExecuteError::ArtifactMissing("grpc artifact_id has no bytes".into()))
}

pub fn snake_to_camel(s: &str) -> String {
    let mut out = String::new();
    let mut up = false;
    for c in s.chars() {
        if c == '_' {
            up = true;
            continue;
        }
        if up {
            for u in c.to_uppercase() {
                out.push(u);
            }
            up = false;
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod auth_reject_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_call::HttpCall;
    use crate::types::{ExecuteMode, ExecuteOptions, InvokeInput};
    use mazbri_core::net::ssrf::SsrfChecker;
    use mazbri_core::{ADAPTER_HTTP_JSON, BodyEncoding, ChannelEgressSpec, EgressRequestSpec};
    use std::collections::HashMap;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn auth_with(headers: HashMap<String, String>, query: Vec<(String, String)>) -> AppliedAuth {
        AppliedAuth {
            headers,
            query,
            metadata: HashMap::new(),
            token: None,
        }
    }

    fn spec_hq(
        headers: HashMap<String, String>,
        query: HashMap<String, String>,
    ) -> ChannelEgressSpec {
        ChannelEgressSpec {
            adapter: ADAPTER_HTTP_JSON.into(),
            request: EgressRequestSpec {
                headers: if headers.is_empty() {
                    None
                } else {
                    Some(headers)
                },
                query: if query.is_empty() { None } else { Some(query) },
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn merge_headers_auth_first_spec_or_insert() {
        let auth = auth_with(
            [("Authorization".into(), "Bearer t".into())]
                .into_iter()
                .collect(),
            vec![],
        );
        let spec = spec_hq(
            [
                ("Authorization".into(), "Bearer hand".into()),
                ("X-Version".into(), "1".into()),
            ]
            .into_iter()
            .collect(),
            HashMap::new(),
        );
        let merged = merge_request_headers(&auth, &spec);
        assert_eq!(
            merged.get("Authorization").map(String::as_str),
            Some("Bearer t")
        );
        assert_eq!(merged.get("X-Version").map(String::as_str), Some("1"));
    }

    #[test]
    fn merge_query_appends_spec_after_auth() {
        let auth = auth_with(HashMap::new(), vec![("token".into(), "abc".into())]);
        let spec = spec_hq(
            HashMap::new(),
            [("appId".into(), "1".into())].into_iter().collect(),
        );
        let q = merge_request_query(&auth, &spec);
        assert_eq!(
            q,
            vec![("token".into(), "abc".into()), ("appId".into(), "1".into()),]
        );
    }

    #[test]
    fn content_type_override_wins_over_kv_header() {
        let auth = auth_with(HashMap::new(), vec![]);
        let spec = ChannelEgressSpec {
            adapter: ADAPTER_HTTP_JSON.into(),
            request: EgressRequestSpec {
                headers: Some(
                    [("Content-Type".into(), "text/plain".into())]
                        .into_iter()
                        .collect(),
                ),
                content_type: Some("application/vnd.api+json".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut merged = merge_request_headers(&auth, &spec);
        apply_json_content_type_override(&mut merged, &spec);
        let ct = merged
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.as_str());
        assert_eq!(ct, Some("application/vnd.api+json"));
    }

    #[test]
    fn form_encoding_forces_urlencoded_ignoring_override() {
        let mut headers = HashMap::new();
        headers.insert("Content-Type".into(), "application/json".into());
        let spec = ChannelEgressSpec {
            adapter: ADAPTER_HTTP_JSON.into(),
            request: EgressRequestSpec {
                content_type: Some("application/vnd.api+json".into()),
                body_encoding: BodyEncoding::Form,
                ..Default::default()
            },
            ..Default::default()
        };
        apply_json_content_type_override(&mut headers, &spec);
        force_urlencoded_content_type(&mut headers);
        let ct = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.as_str());
        assert_eq!(ct, Some("application/x-www-form-urlencoded"));
    }

    fn invoke_input(request_id: &str) -> InvokeInput {
        InvokeInput {
            supplier_id: "s".into(),
            supplier_code: "s".into(),
            channel_id: "c".into(),
            request_id: request_id.into(),
            payload: serde_json::json!({}),
            raw_payload_json: None,
            spec: std::sync::Arc::new(ChannelEgressSpec {
                adapter: ADAPTER_HTTP_JSON.into(),
                base_url: "http://127.0.0.1".into(),
                ..Default::default()
            }),
            spec_validated: false,
            config: None,
            timeout: Duration::from_secs(2),
            mode: ExecuteMode::Business,
            options: ExecuteOptions::default(),
            credentials: HashMap::new(),
            pipeline_keys: None,
            artifact_bytes: None,
            descriptor_pool: None,
            cache_key: None,
        }
    }

    async fn capture_dispatch(headers: HashMap<String, String>, request_id: &str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await;
            let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let ssrf = SsrfChecker::with_allow_private_and_loopback(true, true);
        let input = invoke_input(request_id);
        let auth = auth_with(HashMap::new(), vec![]);
        let pipeline_keys = crate::crypto_pipeline::PipelineKeys::empty();
        let registry = mazbri_crypto::AlgorithmRegistry::global();
        let ws_pool = crate::ws_pool::WsPool::new(crate::ws_pool::WsPoolConfig::default());
        let invalidation = mazbri_core::AuthInvalidationSpec::default();
        let wire_clock = WireClock::new();
        let ctx = AdapterCtx {
            client: &client,
            h2c_client: &client,
            ssrf: &ssrf,
            input: &input,
            base_url: "http://127.0.0.1",
            auth: &auth,
            timeout: Duration::from_secs(2),
            ws_pool: &ws_pool,
            pipeline_keys: &pipeline_keys,
            registry,
            invalidation: &invalidation,
            ws_stale_retry: None,
            observer: &crate::observe::NoopObserver,
            retry_log: &crate::observe::RetryLog::default(),
            wire_clock: &wire_clock,
        };
        let url = format!("http://{addr}/");
        dispatch_http(
            &ctx,
            HttpCall {
                method: "GET",
                url: &url,
                headers,
                body: None,
                timeout: Duration::from_secs(2),
            },
        )
        .await
        .unwrap();
        rx.await.unwrap()
    }

    fn header_line<'a>(raw: &'a str, name: &str) -> Option<&'a str> {
        let want = format!("{name}:");
        raw.lines().find_map(|line| {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with(&want) {
                Some(line.split_once(':').map_or("", |(_, v)| v.trim()))
            } else {
                None
            }
        })
    }

    #[tokio::test]
    async fn dispatch_http_inserts_x_request_id_when_missing() {
        let raw = capture_dispatch(HashMap::new(), "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa").await;
        assert_eq!(
            header_line(&raw.to_ascii_lowercase(), "x-request-id"),
            Some("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa")
        );
    }

    #[tokio::test]
    async fn dispatch_http_does_not_overwrite_existing_x_request_id() {
        let mut headers = HashMap::new();
        headers.insert("X-Request-Id".into(), "already-set".into());
        let raw = capture_dispatch(headers, "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb").await;
        assert_eq!(
            header_line(&raw.to_ascii_lowercase(), "x-request-id"),
            Some("already-set")
        );
    }

    #[tokio::test]
    async fn dispatch_http_skips_empty_request_id() {
        let raw = capture_dispatch(HashMap::new(), "").await;
        assert!(header_line(&raw.to_ascii_lowercase(), "x-request-id").is_none());
    }
}
