use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use thiserror::Error;

use mazbri_core::{AdapterKind, BodyEncoding, ChannelEgressSpec, SupplierConfig};

use crate::crypto_pipeline::PipelineKeys;

/// Default max body bytes captured into stage summaries (64 KiB).
pub const DEFAULT_MAX_BODY_CAPTURE: usize = 64 * 1024;

/// 单次 `Invoke` 内全部真实对外部上游网络 I/O 耗时的纳秒级原子累加器。
#[derive(Debug, Default)]
pub struct WireClock {
    nanos: AtomicU64,
}

impl WireClock {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            nanos: AtomicU64::new(0),
        }
    }

    pub fn add(&self, duration: Duration) {
        let ns = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        self.nanos.fetch_add(ns, Ordering::Relaxed);
    }

    #[must_use]
    pub fn total(&self) -> Duration {
        Duration::from_nanos(self.nanos.load(Ordering::Relaxed))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecuteMode {
    /// Production bypass path (no detailed stages unless `collect_trace`).
    Production,
    /// Only fetch/inject auth token stages; no business upstream call.
    AuthOnly,
    /// Full business call with stages.
    Business,
    /// Render transforms only; no network.
    TransformPreview,
    /// Live run against published supplier config (same as business).
    Live,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecuteOptions {
    #[serde(default = "default_max_body")]
    pub max_body_capture_bytes: usize,
    #[serde(default = "default_true")]
    pub mask_secrets: bool,
    /// Collect stage traces even in Production mode.
    #[serde(default)]
    pub collect_trace: bool,
}

const fn default_max_body() -> usize {
    DEFAULT_MAX_BODY_CAPTURE
}
const fn default_true() -> bool {
    true
}

impl Default for ExecuteOptions {
    fn default() -> Self {
        Self {
            max_body_capture_bytes: DEFAULT_MAX_BODY_CAPTURE,
            mask_secrets: true,
            collect_trace: false,
        }
    }
}

#[derive(Debug, Clone)]
pub enum BodyKind {
    Json(String),
    Form(String),
    Xml(String),
    Raw {
        body: String,
        content_type: String,
    },
    Multipart {
        body: Arc<[u8]>,
        content_type: String,
    },
}

impl BodyKind {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Json(s) | Self::Form(s) | Self::Xml(s) => s,
            Self::Raw { body, .. } => body,
            Self::Multipart { body, .. } => {
                std::str::from_utf8(body).unwrap_or("[binary multipart body]")
            }
        }
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Json(s) | Self::Form(s) | Self::Xml(s) => s.as_bytes(),
            Self::Raw { body, .. } => body.as_bytes(),
            Self::Multipart { body, .. } => body.as_ref(),
        }
    }

    #[must_use]
    pub fn into_string(self) -> String {
        match self {
            Self::Json(s) | Self::Form(s) | Self::Xml(s) => s,
            Self::Raw { body, .. } => body,
            Self::Multipart { body, .. } => String::from_utf8(body.as_ref().to_vec())
                .unwrap_or_else(|_| format!("[binary multipart body: {} bytes]", body.len())),
        }
    }

    #[must_use]
    pub fn is_json(&self) -> bool {
        matches!(self, Self::Json(_))
    }

    #[must_use]
    pub fn content_type(&self) -> &str {
        match self {
            Self::Json(_) => "application/json",
            Self::Form(_) => "application/x-www-form-urlencoded",
            Self::Xml(_) => "text/xml; charset=utf-8",
            Self::Raw { content_type, .. } | Self::Multipart { content_type, .. } => content_type,
        }
    }

    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Json(s) | Self::Form(s) | Self::Xml(s) => s.into_bytes(),
            Self::Raw { body, .. } => body.into_bytes(),
            Self::Multipart { body, .. } => body.as_ref().to_vec(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    pub final_url: String,
    pub method: String,
    pub path: String,
    /// 实际出站协议：`HTTP/1.1` / `HTTP/2` / `WebSocket`；未真正发出时为空。
    pub protocol: String,
    /// 本次出站调用的真实网络收发耗时（含读取响应体完成）。
    #[serde(skip, default)]
    pub wire_duration: Duration,
}

/// Production / workbench invoke: tenant JSON object + channel egress spec.
#[derive(Debug, Clone)]
pub struct InvokeInput {
    pub supplier_id: String,
    pub supplier_code: String,
    pub channel_id: String,
    pub request_id: String,
    pub payload: serde_json::Value,
    /// 生产直通模式下已校验顶层为对象的原始 JSON 文本（非 `None` 时跳过请求侧 `Value` DOM 序列化）。
    pub raw_payload_json: Option<String>,
    pub spec: Arc<ChannelEgressSpec>,
    /// 为 true 时表示 `spec` 已通过 `parse_and_validate_egress` 校验（跳过每请求重复校验）。
    pub spec_validated: bool,
    pub config: Option<Arc<SupplierConfig>>,
    pub timeout: Duration,
    pub mode: ExecuteMode,
    pub options: ExecuteOptions,
    /// Decrypted credential map (supplier `auth_flow.credentials`).
    pub credentials: HashMap<String, String>,
    /// 显式注入的共享流水线密钥（bypass 预生成缓存复用）；`None` 时引擎从 `credentials` 推导。
    pub pipeline_keys: Option<Arc<PipelineKeys>>,
    /// gRPC `FileDescriptorSet` / optional WSDL bytes.
    pub artifact_bytes: Option<Arc<[u8]>>,
    /// 预编译的 gRPC `DescriptorPool`（避免每请求重复解码 protobuf 描述集）。
    pub descriptor_pool: Option<Arc<prost_reflect::DescriptorPool>>,
    pub cache_key: Option<String>,
}

/// 判断当前调用是否满足请求侧零 DOM JSON 直通条件。
#[must_use]
pub fn can_passthrough_request_json(
    spec: &ChannelEgressSpec,
    mode: ExecuteMode,
    options: &ExecuteOptions,
) -> bool {
    let method = spec.request.method.trim();
    matches!(mode, ExecuteMode::Production)
        && !options.collect_trace
        && spec.crypto.is_none()
        && spec.request.body_encoding == BodyEncoding::Json
        && !method.eq_ignore_ascii_case("GET")
        && !method.eq_ignore_ascii_case("HEAD")
        && match spec.adapter_kind() {
            Ok(AdapterKind::HttpJson) => true,
            Ok(AdapterKind::HttpEnvelope) => spec.wrap_name() == "none",
            _ => false,
        }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BizError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UpstreamMeta {
    pub status: u16,
    pub url: String,
    pub adapter: String,
    pub latency_ms: u64,
    /// 外部上游真实网络累计微秒耗时。
    #[serde(default)]
    pub latency_us: u64,
    /// 实际出站 method / path / 协议（访问日志记真实出站值，而不是 gRPC hop 的值）。
    pub method: String,
    pub path: String,
    pub protocol: String,
    /// 上游响应回来的流水号，按 egress spec `response.request_id_header`（缺省 `x-request-id`）读取。
    pub request_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvokeResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub stages: Vec<StageResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
    /// 生产直通模式下已通过语法校验的原始 JSON 响应串（避免 `Value` 解析再序列化）。
    #[serde(skip)]
    pub raw_payload_json: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub biz_error: Option<BizError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_meta: Option<UpstreamMeta>,
    #[serde(skip)]
    pub token: Option<String>,
    /// Raw outbound response (workbench assertions / previews).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response: Option<OutboundResponse>,
    /// 本次调用内部发生的重试次数（认证换票、WS 换新连接）。
    #[serde(default)]
    pub internal_retries: u32,
    /// 每次内部重试的原因，顺序与发生顺序一致。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retry_reasons: Vec<RetryReason>,
    /// 判定为认证被拒但未重试时的原因。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_skipped: Option<RetrySkip>,
    /// 各阶段耗时（总是采集，不受 `collect_trace` 影响）。
    #[serde(skip)]
    pub stage_timings: Vec<StageTiming>,
}

/// 内部重试原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryReason {
    AuthRejected(AuthRejectTrigger),
    StaleConnection,
}

impl RetryReason {
    /// 透传给网关 / 指标用的闭集标签，例如 `auth_rejected:jsonrpc_code`。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::AuthRejected(AuthRejectTrigger::HttpStatus(_)) => "auth_rejected:http_status",
            Self::AuthRejected(AuthRejectTrigger::JsonRpcCode(_)) => "auth_rejected:jsonrpc_code",
            Self::AuthRejected(AuthRejectTrigger::BodyMatch) => "auth_rejected:body_match",
            Self::AuthRejected(AuthRejectTrigger::WsClosedBeforeReply) => "auth_rejected:ws_close",
            Self::StaleConnection => "stale_connection",
        }
    }
}

/// 认证被拒却未重试的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetrySkip {
    /// `auth_retry_enabled=false`。
    Disabled,
    /// 重试预算耗尽。
    Budget,
}

impl RetrySkip {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Budget => "budget",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageSummary {
    pub method: Option<String>,
    pub url: Option<String>,
    pub headers_masked: Option<HashMap<String, String>>,
    pub body_preview: Option<String>,
    pub status: Option<u16>,
    pub extracted: Option<serde_json::Value>,
    pub detail: Option<String>,
}

/// 生产路径也采集的轻量阶段耗时（不含请求 / 响应摘要），bypass 据此写阶段日志。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageTiming {
    pub name: String,
    pub us: u64,
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageResult {
    pub name: String,
    pub ok: bool,
    pub latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_summary: Option<StageSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_summary: Option<StageSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ExecuteError {
    #[error("CONFIG_INVALID: {0}")]
    ConfigInvalid(String),
    #[error("SSRF_BLOCKED: {0}")]
    SsrfBlocked(String),
    #[error("AUTH_TOKEN_FAILED: {0}")]
    AuthTokenFailed(String),
    #[error("UPSTREAM_TRANSPORT: {0}")]
    UpstreamTransport(String),
    #[error("UPSTREAM_HTTP: {0}")]
    UpstreamHttp(String),
    #[error("INVALID_METHOD: {0}")]
    InvalidMethod(String),
    #[error("SPEC_INVALID: {0}")]
    SpecInvalid(String),
    #[error("ADAPTER_FAILED: {0}")]
    AdapterFailed(String),
    #[error("ARTIFACT_MISSING: {0}")]
    ArtifactMissing(String),
    /// 上游按认证失效规则拒绝了凭据（已换票重试仍被拒，或按配置不重试）。
    #[error("UPSTREAM_AUTH_REJECTED: {0}")]
    UpstreamAuthRejected(String),
    #[error("{0}")]
    Other(String),
}

impl ExecuteError {
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::ConfigInvalid(_) => "CONFIG_INVALID",
            Self::SsrfBlocked(_) => "SSRF_BLOCKED",
            Self::AuthTokenFailed(_) => "AUTH_TOKEN_FAILED",
            Self::UpstreamTransport(_) => "UPSTREAM_TRANSPORT",
            Self::UpstreamHttp(_) => "UPSTREAM_HTTP",
            Self::InvalidMethod(_) => "INVALID_METHOD",
            Self::SpecInvalid(_) => "SPEC_INVALID",
            Self::AdapterFailed(_) => "ADAPTER_FAILED",
            Self::ArtifactMissing(_) => "ARTIFACT_MISSING",
            Self::UpstreamAuthRejected(_) => "UPSTREAM_AUTH_REJECTED",
            Self::Other(_) => "UPSTREAM_ERROR",
        }
    }
}

/// 认证被拒的触发信号（来自上游认证失效规则）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthRejectTrigger {
    HttpStatus(u16),
    JsonRpcCode(i64),
    BodyMatch,
    WsClosedBeforeReply,
}

impl AuthRejectTrigger {
    /// 指标 / 日志用的闭集标签。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::HttpStatus(_) => "http_status",
            Self::JsonRpcCode(_) => "jsonrpc_code",
            Self::BodyMatch => "body_match",
            Self::WsClosedBeforeReply => "ws_close",
        }
    }
}

impl std::fmt::Display for AuthRejectTrigger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HttpStatus(code) => write!(f, "http_status={code}"),
            Self::JsonRpcCode(code) => write!(f, "jsonrpc_code={code}"),
            Self::BodyMatch => f.write_str("body_match"),
            Self::WsClosedBeforeReply => f.write_str("ws_close"),
        }
    }
}

/// 认证被拒的证据：携带本次使用的令牌，供引擎比较后作废。
#[derive(Clone, PartialEq, Eq)]
pub struct AuthRejection {
    pub trigger: AuthRejectTrigger,
    pub token: String,
}

impl std::fmt::Debug for AuthRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthRejection")
            .field("trigger", &self.trigger)
            .field("token", &"<redacted>")
            .finish()
    }
}
