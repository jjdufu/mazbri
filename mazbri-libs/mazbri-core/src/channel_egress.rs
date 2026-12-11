//! Channel egress spec (`channels.config.egress`) — unique source of truth
//! for code-free outbound adapters.
//!
//! Gateway validates the object and forwards it to bypass; bypass / workbench
//! execute it through `mazbri-upstream-runtime`. Protocol work does **not**
//! live in the gateway.

use crate::crypto::supplier_secrets::{
    KeyringRef, SupplierSecretsError, decrypt_secret_with_aad, encrypt_secret_with_aad,
    is_encrypted_secret, supplier_secrets_key,
};
use mazbri_crypto::profile::UpstreamCryptoProfile;
use mazbri_crypto::registry::AlgorithmRegistry;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use thiserror::Error;

/// Closed adapter enum (wire names are `snake_case`).
pub const ADAPTER_HTTP_JSON: &str = "http_json";
pub const ADAPTER_HTTP_ENVELOPE: &str = "http_envelope";
pub const ADAPTER_SIGN_FORM: &str = "sign_form";
pub const ADAPTER_JSONRPC: &str = "jsonrpc";
pub const ADAPTER_GRAPHQL: &str = "graphql";
pub const ADAPTER_GRPC: &str = "grpc";
pub const ADAPTER_SOAP_XML: &str = "soap_xml";
pub const ADAPTER_WS_UNARY: &str = "ws_unary";
pub const ADAPTER_JOB_POLL: &str = "job_poll";

pub const AUTH_NONE: &str = "none";
pub const AUTH_SKIP: &str = "skip";
pub const AUTH_API_KEY: &str = "api_key";
pub const AUTH_OAUTH_CC_FORM: &str = "oauth_cc_form";
pub const AUTH_GETTOKEN: &str = "gettoken";
pub const AUTH_BASIC: &str = "basic";
pub const AUTH_SIGN_FORM: &str = "sign_form";
pub const AUTH_GRPC_METADATA: &str = "grpc_metadata";
pub const AUTH_BEARER: &str = "bearer";
pub const AUTH_JWT: &str = "jwt";
pub const AUTH_DIGEST: &str = "digest";
pub const AUTH_AWS_SIGV4: &str = "aws_sigv4";
pub const AUTH_HAWK: &str = "hawk";

pub const WRAP_METHOD_BIZ_CONTENT: &str = "method_biz_content";
pub const WRAP_NONE: &str = "none";

const KNOWN_ADAPTERS: &[&str] = &[
    ADAPTER_HTTP_JSON,
    ADAPTER_HTTP_ENVELOPE,
    ADAPTER_SIGN_FORM,
    ADAPTER_JSONRPC,
    ADAPTER_GRAPHQL,
    ADAPTER_GRPC,
    ADAPTER_SOAP_XML,
    ADAPTER_WS_UNARY,
    ADAPTER_JOB_POLL,
];

const KNOWN_AUTH: &[&str] = &[
    AUTH_NONE,
    AUTH_SKIP,
    AUTH_API_KEY,
    AUTH_OAUTH_CC_FORM,
    AUTH_GETTOKEN,
    AUTH_BASIC,
    AUTH_SIGN_FORM,
    AUTH_GRPC_METADATA,
    AUTH_BEARER,
    AUTH_JWT,
    AUTH_DIGEST,
    AUTH_AWS_SIGV4,
    AUTH_HAWK,
];

const KNOWN_WRAPS: &[&str] = &[WRAP_METHOD_BIZ_CONTENT, WRAP_NONE];

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ChannelEgressError {
    #[error("{0}")]
    Message(String),
}

impl ChannelEgressError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self::Message(msg.into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterKind {
    HttpJson,
    HttpEnvelope,
    SignForm,
    Jsonrpc,
    Graphql,
    Grpc,
    SoapXml,
    WsUnary,
    JobPoll,
}

impl AdapterKind {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn parse(s: &str) -> Result<Self, ChannelEgressError> {
        match s.trim() {
            ADAPTER_HTTP_JSON => Ok(Self::HttpJson),
            ADAPTER_HTTP_ENVELOPE => Ok(Self::HttpEnvelope),
            ADAPTER_SIGN_FORM => Ok(Self::SignForm),
            ADAPTER_JSONRPC => Ok(Self::Jsonrpc),
            ADAPTER_GRAPHQL => Ok(Self::Graphql),
            ADAPTER_GRPC => Ok(Self::Grpc),
            ADAPTER_SOAP_XML => Ok(Self::SoapXml),
            ADAPTER_WS_UNARY => Ok(Self::WsUnary),
            ADAPTER_JOB_POLL => Ok(Self::JobPoll),
            other => Err(ChannelEgressError::new(format!(
                "unknown egress.adapter '{other}': known=[{}]",
                KNOWN_ADAPTERS.join(", ")
            ))),
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HttpJson => ADAPTER_HTTP_JSON,
            Self::HttpEnvelope => ADAPTER_HTTP_ENVELOPE,
            Self::SignForm => ADAPTER_SIGN_FORM,
            Self::Jsonrpc => ADAPTER_JSONRPC,
            Self::Graphql => ADAPTER_GRAPHQL,
            Self::Grpc => ADAPTER_GRPC,
            Self::SoapXml => ADAPTER_SOAP_XML,
            Self::WsUnary => ADAPTER_WS_UNARY,
            Self::JobPoll => ADAPTER_JOB_POLL,
        }
    }

    #[must_use]
    pub fn known() -> &'static [&'static str] {
        KNOWN_ADAPTERS
    }

    #[must_use]
    pub fn requires_operation(self) -> bool {
        !matches!(self, Self::HttpJson)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthProfile {
    None,
    Skip,
    ApiKey,
    OauthCcForm,
    Gettoken,
    Basic,
    SignForm,
    GrpcMetadata,
    Bearer,
    Jwt,
    Digest,
    AwsSigV4,
    Hawk,
}

impl AuthProfile {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn parse(s: &str) -> Result<Self, ChannelEgressError> {
        match s.trim() {
            AUTH_NONE | "" => Ok(Self::None),
            AUTH_SKIP => Ok(Self::Skip),
            AUTH_API_KEY => Ok(Self::ApiKey),
            AUTH_OAUTH_CC_FORM => Ok(Self::OauthCcForm),
            AUTH_GETTOKEN => Ok(Self::Gettoken),
            AUTH_BASIC => Ok(Self::Basic),
            AUTH_SIGN_FORM => Ok(Self::SignForm),
            AUTH_GRPC_METADATA => Ok(Self::GrpcMetadata),
            AUTH_BEARER => Ok(Self::Bearer),
            AUTH_JWT => Ok(Self::Jwt),
            AUTH_DIGEST => Ok(Self::Digest),
            AUTH_AWS_SIGV4 => Ok(Self::AwsSigV4),
            AUTH_HAWK => Ok(Self::Hawk),
            other => Err(ChannelEgressError::new(format!(
                "unknown egress.auth.profile '{other}': known=[{}]",
                KNOWN_AUTH.join(", ")
            ))),
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => AUTH_NONE,
            Self::Skip => AUTH_SKIP,
            Self::ApiKey => AUTH_API_KEY,
            Self::OauthCcForm => AUTH_OAUTH_CC_FORM,
            Self::Gettoken => AUTH_GETTOKEN,
            Self::Basic => AUTH_BASIC,
            Self::SignForm => AUTH_SIGN_FORM,
            Self::GrpcMetadata => AUTH_GRPC_METADATA,
            Self::Bearer => AUTH_BEARER,
            Self::Jwt => AUTH_JWT,
            Self::Digest => AUTH_DIGEST,
            Self::AwsSigV4 => AUTH_AWS_SIGV4,
            Self::Hawk => AUTH_HAWK,
        }
    }

    #[must_use]
    pub fn known() -> &'static [&'static str] {
        KNOWN_AUTH
    }

    #[must_use]
    pub fn is_none(self) -> bool {
        matches!(self, Self::None | Self::Skip)
    }

    #[must_use]
    pub fn uses_ticket(self) -> bool {
        matches!(self, Self::OauthCcForm | Self::Gettoken)
    }

    #[must_use]
    pub fn uses_inject(self) -> bool {
        matches!(
            self,
            Self::ApiKey
                | Self::OauthCcForm
                | Self::Gettoken
                | Self::GrpcMetadata
                | Self::Bearer
                | Self::Jwt
        )
    }

    #[must_use]
    pub fn needs_http_challenge_or_sign(self) -> bool {
        matches!(self, Self::Digest | Self::AwsSigV4 | Self::Hawk)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct AuthInjectSpec {
    #[serde(default = "default_inject_to")]
    pub to: String,
    #[serde(default)]
    pub key: String,
    #[serde(default = "default_inject_format")]
    pub format: String,
}

fn default_inject_to() -> String {
    "header".into()
}
fn default_inject_format() -> String {
    "Bearer {}".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct AuthCredentialKeys {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct AuthJwtSpec {
    /// HS256 | HS384 | HS512 | RS256 | RS384 | RS512. Empty = HS256.
    #[serde(default)]
    pub algorithm: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claims_tpl: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kid: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct AuthDigestSpec {
    /// MD5 | SHA-256. Empty = MD5.
    #[serde(default)]
    pub algorithm: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realm: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct AuthAwsSpec {
    pub region: String,
    pub service: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct AuthHawkSpec {
    /// sha256 (default).
    #[serde(default)]
    pub algorithm: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ext: Option<String>,
}

/// 「认证被拒」识别规则。命中即视为上游未执行业务：作废当前令牌，换票后重试一次。
///
/// 规则全部来自配置，代码不内置任何上游私有错误码。渠道 `egress.auth.invalidation`
/// 未声明时继承供应商 `auth_flow.invalidation`，两者都未声明时取 [`Default`]（仅 HTTP 401）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AuthInvalidationSpec {
    /// 命中即判定认证被拒的 HTTP 状态码。省略时为 `[401]`（RFC 6750 §3.1）；显式 `[]` 表示不按状态码判定。
    #[serde(default = "default_invalidation_status")]
    pub http_status: Vec<u16>,
    /// JSON-RPC `error.code` 命中集合。JSON-RPC 2.0 没有标准的「未认证」码，必须按上游声明；省略为空。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jsonrpc_codes: Vec<i64>,
    /// 响应体 `JSONPath` 命中规则（任一命中即判定），用于 HTTP 200 + 体内错误码的上游。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub body_match: Vec<BodyMatchRule>,
    /// `ws_unary`：新握手的连接在收到任何回复帧前被对端关闭，判定为认证被拒。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ws_close_before_reply: bool,
}

impl Default for AuthInvalidationSpec {
    fn default() -> Self {
        Self {
            http_status: default_invalidation_status(),
            jsonrpc_codes: Vec::new(),
            body_match: Vec::new(),
            ws_close_before_reply: false,
        }
    }
}

impl AuthInvalidationSpec {
    /// 按渠道适配器裁掉不适用的字段（供应商级规则下发到具体渠道时使用）。
    #[must_use]
    pub fn for_adapter(mut self, adapter: AdapterKind) -> Self {
        if adapter != AdapterKind::Jsonrpc {
            self.jsonrpc_codes.clear();
        }
        if adapter != AdapterKind::WsUnary {
            self.ws_close_before_reply = false;
        }
        self
    }
}

/// 响应体命中规则：`path` 处的取值等于 `equals` 中任一值即命中。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BodyMatchRule {
    /// 平台 `JSONPath` 子集，例如 `$.code`、`$.error.status`。
    pub path: String,
    /// 按 JSON 值比较，字符串与数字不互转。
    pub equals: Vec<serde_json::Value>,
}

fn default_invalidation_status() -> Vec<u16> {
    vec![401]
}

/// 校验与适配器无关的规则部分（渠道与供应商共用）；`field` 为报错用的字段前缀。
///
/// # Errors
///
/// 状态码不在 400–599、状态码重复、`body_match.path` 非法或 `equals` 为空时返回错误。
pub fn validate_invalidation_rules(spec: &AuthInvalidationSpec, field: &str) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for code in &spec.http_status {
        if !(400..=599).contains(code) {
            return Err(format!(
                "{field}.http_status 取值必须在 400..=599 之间，当前为 {code}"
            ));
        }
        if !seen.insert(*code) {
            return Err(format!("{field}.http_status 存在重复值 {code}"));
        }
    }
    let mut seen_rpc = std::collections::HashSet::new();
    for code in &spec.jsonrpc_codes {
        if !seen_rpc.insert(*code) {
            return Err(format!("{field}.jsonrpc_codes 存在重复值 {code}"));
        }
    }
    for (i, rule) in spec.body_match.iter().enumerate() {
        crate::json_path::validate_json_path(&rule.path)
            .map_err(|e| format!("{field}.body_match[{i}].path 非法：{e}"))?;
        if rule.path.trim() == "$" || rule.path.trim().is_empty() {
            return Err(format!("{field}.body_match[{i}].path 不能是根路径"));
        }
        if rule.equals.is_empty() {
            return Err(format!("{field}.body_match[{i}].equals 不能为空"));
        }
    }
    Ok(())
}

fn validate_auth_invalidation(
    spec: &AuthInvalidationSpec,
    profile: AuthProfile,
    adapter: AdapterKind,
) -> Result<(), ChannelEgressError> {
    const FIELD: &str = "egress.auth.invalidation";
    if profile == AuthProfile::None {
        return Err(ChannelEgressError::new(format!(
            "{FIELD} 不能用于 profile=none（没有可作废的令牌）"
        )));
    }
    validate_invalidation_rules(spec, FIELD).map_err(ChannelEgressError::new)?;
    if !spec.jsonrpc_codes.is_empty() && adapter != AdapterKind::Jsonrpc {
        return Err(ChannelEgressError::new(format!(
            "{FIELD}.jsonrpc_codes 仅用于 jsonrpc 适配器"
        )));
    }
    if spec.ws_close_before_reply && adapter != AdapterKind::WsUnary {
        return Err(ChannelEgressError::new(format!(
            "{FIELD}.ws_close_before_reply 仅用于 ws_unary 适配器"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct AuthSpec {
    #[serde(default = "default_auth_profile")]
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_jsonpath: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry_jsonpath: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body_tpl: Option<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub headers: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inject: Option<AuthInjectSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_keys: Option<AuthCredentialKeys>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jwt: Option<AuthJwtSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<AuthDigestSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aws: Option<AuthAwsSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hawk: Option<AuthHawkSpec>,
    /// 认证失效识别规则；对所有 profile 生效，不随换票字段清除。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalidation: Option<AuthInvalidationSpec>,
}

fn default_auth_profile() -> String {
    AUTH_NONE.into()
}

impl AuthSpec {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn profile_kind(&self) -> Result<AuthProfile, ChannelEgressError> {
        AuthProfile::parse(&self.profile)
    }
}

fn clear_ticket_fields(spec: &mut AuthSpec) {
    spec.token_path = None;
    spec.token_url = None;
    spec.token_method = None;
    spec.token_jsonpath = None;
    spec.expiry_jsonpath = None;
    spec.request_body_tpl = None;
}

fn clear_nested_specs(spec: &mut AuthSpec) {
    spec.jwt = None;
    spec.digest = None;
    spec.aws = None;
    spec.hawk = None;
}

/// Drop fields that the selected profile must not persist.
/// `None` means the caller should set `egress.auth = None`.
#[must_use]
pub fn sanitize_auth_spec(mut spec: AuthSpec) -> Option<AuthSpec> {
    let Ok(profile) = AuthProfile::parse(&spec.profile) else {
        return Some(spec);
    };
    spec.profile = profile.as_str().to_string();
    match profile {
        AuthProfile::None => None,
        AuthProfile::Skip | AuthProfile::SignForm => {
            clear_ticket_fields(&mut spec);
            spec.headers.clear();
            spec.inject = None;
            spec.credential_keys = None;
            clear_nested_specs(&mut spec);
            Some(spec)
        }
        AuthProfile::Basic => {
            clear_ticket_fields(&mut spec);
            spec.inject = None;
            spec.credential_keys = None;
            clear_nested_specs(&mut spec);
            Some(spec)
        }
        AuthProfile::ApiKey | AuthProfile::Bearer => {
            clear_ticket_fields(&mut spec);
            spec.headers.clear();
            clear_nested_specs(&mut spec);
            Some(spec)
        }
        AuthProfile::OauthCcForm | AuthProfile::Gettoken => {
            spec.jwt = None;
            spec.digest = None;
            spec.aws = None;
            spec.hawk = None;
            Some(spec)
        }
        AuthProfile::GrpcMetadata => {
            clear_ticket_fields(&mut spec);
            spec.headers.clear();
            spec.credential_keys = None;
            clear_nested_specs(&mut spec);
            let mut inject = spec.inject.unwrap_or_default();
            inject.to = "metadata".into();
            spec.inject = Some(inject);
            Some(spec)
        }
        AuthProfile::Jwt => {
            clear_ticket_fields(&mut spec);
            spec.headers.clear();
            spec.digest = None;
            spec.aws = None;
            spec.hawk = None;
            Some(spec)
        }
        AuthProfile::Digest => {
            clear_ticket_fields(&mut spec);
            spec.headers.clear();
            spec.inject = None;
            spec.credential_keys = None;
            spec.jwt = None;
            spec.aws = None;
            spec.hawk = None;
            Some(spec)
        }
        AuthProfile::AwsSigV4 => {
            clear_ticket_fields(&mut spec);
            spec.headers.clear();
            spec.inject = None;
            spec.credential_keys = None;
            spec.jwt = None;
            spec.digest = None;
            spec.hawk = None;
            Some(spec)
        }
        AuthProfile::Hawk => {
            clear_ticket_fields(&mut spec);
            spec.headers.clear();
            spec.inject = None;
            spec.credential_keys = None;
            spec.jwt = None;
            spec.digest = None;
            spec.aws = None;
            Some(spec)
        }
    }
}

pub fn sanitize_egress_auth(spec: &mut ChannelEgressSpec) {
    if let Some(auth) = spec.auth.take() {
        spec.auth = sanitize_auth_spec(auth);
    }
}

pub fn profile_is_undeclared(raw: Option<&str>) -> bool {
    matches!(raw.map_or("", str::trim), "" | AUTH_NONE)
}

/// Outbound body encoding of the tenant JSON payload.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum BodyEncoding {
    #[default]
    Json,
    Form,
    Multipart,
    None,
}

impl BodyEncoding {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Form => "form",
            Self::Multipart => "multipart",
            Self::None => "none",
        }
    }
}

/// 单个 `multipart/form-data` 请求允许配置的最大分片数。
pub const MAX_MULTIPART_PARTS: usize = 32;

const fn default_true() -> bool {
    true
}

/// `multipart/form-data` 分片取值语义。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MultipartPartKind {
    Text,
    FileBase64,
}

/// `multipart/form-data` 单分片声明契约。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MultipartPartSpec {
    pub name: String,
    pub source_field: String,
    pub kind: MultipartPartKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default = "default_true")]
    pub required: bool,
}

/// L2 outbound request. Tenant L1 is always JSON (or none).
/// `content_type` overrides JSON MIME only.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct EgressRequestSpec {
    pub method: String,
    pub path: String,
    pub body_encoding: BodyEncoding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrap: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<HashMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<HashMap<String, String>>,
    /// JSON MIME override (`application/vnd.api+json`, …). Ignored for form/multipart/none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub multipart_parts: Vec<MultipartPartSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EgressOkSpec {
    pub path: String,
    #[serde(default)]
    pub eq: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct EgressResponseSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unwrap: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<EgressOkSpec>,
    /// 上游在哪个响应头里回流水号（如 `X-Ca-Request-Id`、`x-amzn-RequestId`）；缺省 `x-request-id`。
    /// 读到的值记入访问日志 `upstream_request_id`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id_header: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct GraphqlSpec {
    #[serde(default)]
    pub document: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variables_map: Option<HashMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enum_map: Option<HashMap<String, String>>,
}

/// `job_poll` 适配器选项（submit-only / 请求级单次 query；**无** invoke 内轮询）。
///
/// - `submit_path`：提交路径；缺省用 `request.path`
/// - `query_path`：状态查询路径模板，须含 `{job_id}`（请求级 `job_poll_mode=query` 时用）
/// - `job_id_jsonpath`：从 **submit** 响应解析 job 标识
///
/// 已删除仅服务同步轮询的 `poll_interval_ms` / `status_jsonpath` / `result_jsonpath` /
/// `message_jsonpath`（`deny_unknown_fields` 下旧草稿含这些键会直接拒收）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct JobPollSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit_path: Option<String>,
    #[serde(default)]
    pub query_path: String,
    #[serde(default)]
    pub job_id_jsonpath: String,
}

/// WebSocket 单次调用选项。组包权威在 [`EgressRequestSpec::wrap`]（与 `http_envelope` 同一套），
/// 此处不重复 `wrap` 字段，避免双写。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct WsUnarySpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// header / query / `first_frame` — closed set, combinable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_in: Option<Vec<String>>,
}

/// `sign_form` 适配器的表单槽位糖：写入 `charset` / `version` / `sign_type` 等字段。
///
/// 签名 / MAC **算法权威**在 [`ChannelEgressSpec::crypto`] 的 `sign`；
/// `sign_type` 仅表示对端表单声明字段，不再单独构成第二套算法闭集。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct SignFormSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// 对端表单中的 `sign_type` 字段值（非算法闭集权威）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct SoapSpec {
    /// Upstream camelCase field → tenant `snake_case` (response reverse map).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field_map: Option<HashMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_fields: Option<Vec<String>>,
}

/// 上游 TLS / 双向 mTLS 配置（供应商默认 + 渠道覆盖）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct UpstreamTlsSpec {
    /// 跳过服务端证书校验（仅超级管理员允许开启）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub insecure_skip_verify: bool,
    /// 自定义根证书或中间证书链 PEM。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_cert: Option<String>,
    /// 双向 mTLS 客户端证书 PEM。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<String>,
    /// 双向 mTLS 客户端私钥 PEM；落库加密为 `enc:v2:<alg>:…`，管理面响应脱敏为 `••••••••`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_key: Option<String>,
}

impl UpstreamTlsSpec {
    /// 判断是否未配置任何自定义 TLS 选项。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.insecure_skip_verify
            && self.ca_cert.as_deref().is_none_or(|s| s.trim().is_empty())
            && self
                .client_cert
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            && self
                .client_key
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
    }

    /// 裁剪空白字符串；若全部为空则收敛为 `None`，保持无自定义 TLS 时序列化指纹零变化。
    #[must_use]
    pub fn normalized(mut self) -> Option<Self> {
        self.ca_cert = self
            .ca_cert
            .take()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self.client_cert = self
            .client_cert
            .take()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self.client_key = self
            .client_key
            .take()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if self.is_empty() { None } else { Some(self) }
    }

    /// 校验 PEM 结构与双向 mTLS 证书/私钥成对完整性。
    ///
    /// # Errors
    ///
    /// PEM 格式缺失标准边界或客户端证书与私钥未成对提供时返回错误描述。
    pub fn validate(&self, prefix: &str) -> Result<(), String> {
        if let Some(ca) = self
            .ca_cert
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && !ca.contains("-----BEGIN CERTIFICATE-----")
        {
            return Err(format!(
                "{prefix}.ca_cert 必须是合法的 PEM 证书（含 -----BEGIN CERTIFICATE-----）"
            ));
        }
        let cert = self
            .client_cert
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let key = self
            .client_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if cert.is_some() != key.is_some() {
            return Err(format!(
                "{prefix}: mTLS 客户端证书（client_cert）与客户端私钥（client_key）必须同时提供"
            ));
        }
        if let Some(c) = cert
            && !c.contains("-----BEGIN CERTIFICATE-----")
        {
            return Err(format!(
                "{prefix}.client_cert 必须是合法的 PEM 证书（含 -----BEGIN CERTIFICATE-----）"
            ));
        }
        if let Some(k) = key
            && !is_encrypted_secret(k)
            && k != "••••••••"
            && k != "********"
            && !(k.contains("-----BEGIN ") && k.contains("PRIVATE KEY-----"))
        {
            return Err(format!(
                "{prefix}.client_key 必须是合法的 PEM 私钥（含 -----BEGIN ... PRIVATE KEY-----）"
            ));
        }
        Ok(())
    }

    /// 写入存储前使用显式归属上下文 `(owner_kind, owner_id)` 加密 `client_key`。
    ///
    /// # Errors
    ///
    /// AEAD 加密失败时返回错误。
    pub fn encrypt_for_storage_with_owner<'a>(
        &mut self,
        keyring: impl KeyringRef<'a>,
        owner_kind: &str,
        owner_id: &str,
    ) -> Result<(), SupplierSecretsError> {
        let kr = keyring.into_keyring();
        if let Some(ref mut ck) = self.client_key {
            let trimmed = ck.trim();
            if !trimmed.is_empty() && !is_encrypted_secret(trimmed) {
                *ck =
                    encrypt_secret_with_aad(trimmed, &*kr, owner_kind, owner_id, "tls.client_key")?;
            }
        }
        Ok(())
    }

    /// 数据面出站前使用显式归属上下文 `(owner_kind, owner_id)` 解密 `client_key`。
    ///
    /// # Errors
    ///
    /// 密文格式非法或解密失败时返回错误。
    pub fn decrypt_for_runtime_with_owner<'a>(
        &mut self,
        keyring: impl KeyringRef<'a>,
        owner_kind: &str,
        owner_id: &str,
    ) -> Result<(), SupplierSecretsError> {
        let kr = keyring.into_keyring();
        if let Some(ref mut ck) = self.client_key {
            let trimmed = ck.trim();
            if !trimmed.is_empty() {
                *ck =
                    decrypt_secret_with_aad(trimmed, &*kr, owner_kind, owner_id, "tls.client_key")?;
            }
        }
        Ok(())
    }

    /// 写入存储前加密 `client_key`（幂等，已加密密文保持不变）。
    ///
    /// # Errors
    ///
    /// AEAD 加密失败时返回错误。
    pub fn encrypt_for_storage<'a>(
        &mut self,
        keyring: impl KeyringRef<'a>,
    ) -> Result<(), SupplierSecretsError> {
        self.encrypt_for_storage_with_owner(keyring, "tls", "global")
    }

    /// 数据面出站前解密 `client_key`。
    ///
    /// # Errors
    ///
    /// 密文格式非法或解密失败时返回错误。
    pub fn decrypt_for_runtime<'a>(
        &mut self,
        keyring: impl KeyringRef<'a>,
    ) -> Result<(), SupplierSecretsError> {
        self.decrypt_for_runtime_with_owner(keyring, "tls", "global")
    }

    /// 计算运行时连接池缓存指纹（SHA-256）。
    #[must_use]
    pub fn fingerprint_bytes(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update([u8::from(self.insecure_skip_verify)]);
        hasher.update(b"\0");
        if let Some(ref ca) = self.ca_cert {
            hasher.update(ca.trim().as_bytes());
        }
        hasher.update(b"\0");
        if let Some(ref cert) = self.client_cert {
            hasher.update(cert.trim().as_bytes());
        }
        hasher.update(b"\0");
        if let Some(ref key) = self.client_key {
            hasher.update(key.trim().as_bytes());
        }
        let digest = hasher.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }
}

/// 脱敏任意 JSON `tls` 对象中的 `client_key`。
pub fn mask_tls_in_json(tls_val: &mut serde_json::Value) {
    if let Some(obj) = tls_val.as_object_mut()
        && let Some(ck) = obj.get_mut("client_key")
        && ck.as_str().is_some_and(|s| !s.trim().is_empty())
    {
        *ck = serde_json::Value::String("••••••••".to_string());
    }
}

/// 当新提交的 `tls.client_key` 为脱敏占位符时，回填旧 `tls.client_key` 密文。
pub fn merge_tls_secret_in_json(
    new_tls: &mut serde_json::Value,
    old_tls: Option<&serde_json::Value>,
) {
    let Some(new_obj) = new_tls.as_object_mut() else {
        return;
    };
    let Some(ck_val) = new_obj.get_mut("client_key") else {
        return;
    };
    let is_masked = ck_val
        .as_str()
        .is_some_and(|s| s == "••••••••" || s == "********");
    if is_masked
        && let Some(old_ck) = old_tls
            .and_then(serde_json::Value::as_object)
            .and_then(|o| o.get("client_key"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
    {
        *ck_val = serde_json::Value::String(old_ck.to_string());
    }
}

/// 脱敏渠道 `config.egress.tls.client_key`（用于列表/详情/审计返回）。
#[must_use]
pub fn mask_channel_config_secrets(mut config: serde_json::Value) -> serde_json::Value {
    if let Some(egress) = config
        .as_object_mut()
        .and_then(|o| o.get_mut("egress"))
        .and_then(serde_json::Value::as_object_mut)
        && let Some(tls) = egress.get_mut("tls")
    {
        mask_tls_in_json(tls);
    }
    config
}

/// 合并渠道 `config.egress.tls.client_key` 掩码占位符。
pub fn merge_channel_config_secrets(
    new_config: &mut serde_json::Value,
    old_config: &serde_json::Value,
) {
    let old_tls = old_config.get("egress").and_then(|e| e.get("tls"));
    if let Some(new_tls) = new_config
        .as_object_mut()
        .and_then(|o| o.get_mut("egress"))
        .and_then(serde_json::Value::as_object_mut)
        .and_then(|e| e.get_mut("tls"))
    {
        merge_tls_secret_in_json(new_tls, old_tls);
    }
}

/// Parsed `channels.config.egress` object.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct ChannelEgressSpec {
    pub adapter: String,
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    pub request: EgressRequestSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<EgressResponseSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graphql: Option<GraphqlSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_poll: Option<JobPollSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws: Option<WsUnarySpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_form: Option<SignFormSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soap: Option<SoapSpec>,
    /// 上游业务体加解密 / 签名 Profile；`None`（或 JSON 无 `crypto` 键）表示不做业务密文，仅原有 JSON wrap/auth。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crypto: Option<UpstreamCryptoProfile>,
    /// 渠道级上游 TLS / 双向 mTLS 覆盖配置；未设置时继承供应商 `config.tls`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<UpstreamTlsSpec>,
}

impl ChannelEgressSpec {
    /// 上游流水号所在的响应头名；未配置时为 `x-request-id`。
    #[must_use]
    pub fn upstream_request_id_header(&self) -> &str {
        self.response
            .as_ref()
            .and_then(|r| r.request_id_header.as_deref())
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .unwrap_or("x-request-id")
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn adapter_kind(&self) -> Result<AdapterKind, ChannelEgressError> {
        AdapterKind::parse(&self.adapter)
    }

    #[must_use]
    pub fn wrap_name(&self) -> &str {
        self.request
            .wrap
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(WRAP_METHOD_BIZ_CONTENT)
    }

    /// 写入存储前绑定渠道 ID 加密 `tls.client_key`。
    ///
    /// # Errors
    ///
    /// 密钥环不可用或 AEAD 加密失败时返回错误。
    pub fn encrypt_secrets_for_storage_with_owner<'a>(
        mut self,
        keyring: impl KeyringRef<'a>,
        channel_id: &str,
    ) -> Result<Self, ChannelEgressError> {
        let kr = keyring.into_keyring();
        self.tls = self.tls.take().and_then(UpstreamTlsSpec::normalized);
        if let Some(ref mut tls) = self.tls {
            tls.encrypt_for_storage_with_owner(&*kr, "channel", channel_id)
                .map_err(|e| ChannelEgressError::new(e.to_string()))?;
        }
        Ok(self)
    }

    /// 数据面出站前绑定渠道 ID 解密 `tls.client_key`。
    ///
    /// # Errors
    ///
    /// 密钥环不可用或密文解密失败时返回错误。
    pub fn decrypt_secrets_for_runtime_with_owner<'a>(
        mut self,
        keyring: impl KeyringRef<'a>,
        channel_id: &str,
    ) -> Result<Self, ChannelEgressError> {
        let kr = keyring.into_keyring();
        if let Some(ref mut tls) = self.tls {
            tls.decrypt_for_runtime_with_owner(&*kr, "channel", channel_id)
                .map_err(|e| ChannelEgressError::new(e.to_string()))?;
        }
        Ok(self)
    }

    /// 写入存储前加密 `tls.client_key`。
    ///
    /// # Errors
    ///
    /// 密钥加载或 AEAD 加密失败时返回错误。
    pub fn encrypt_secrets_for_storage(mut self) -> Result<Self, ChannelEgressError> {
        self.tls = self.tls.take().and_then(UpstreamTlsSpec::normalized);
        if let Some(ref mut tls) = self.tls {
            let key = supplier_secrets_key().map_err(|e| ChannelEgressError::new(e.to_string()))?;
            tls.encrypt_for_storage(key)
                .map_err(|e| ChannelEgressError::new(e.to_string()))?;
        }
        Ok(self)
    }

    /// 数据面出站前解密 `tls.client_key`。
    ///
    /// # Errors
    ///
    /// 密钥加载或密文解密失败时返回错误。
    pub fn decrypt_secrets_for_runtime(mut self) -> Result<Self, ChannelEgressError> {
        if let Some(ref mut tls) = self.tls {
            let key = supplier_secrets_key().map_err(|e| ChannelEgressError::new(e.to_string()))?;
            tls.decrypt_for_runtime(key)
                .map_err(|e| ChannelEgressError::new(e.to_string()))?;
        }
        Ok(self)
    }
}

/// SHA-256 hex of canonical JSON (stable enough for cache keys).
#[must_use]
pub fn hash_egress_spec_json(json: &str) -> String {
    let digest = Sha256::digest(json.as_bytes());
    hex::encode(digest)
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn hash_egress_spec(spec: &ChannelEgressSpec) -> Result<String, ChannelEgressError> {
    let json = serde_json::to_string(spec)
        .map_err(|e| ChannelEgressError::new(format!("serialize egress: {e}")))?;
    Ok(hash_egress_spec_json(&json))
}

/// Parse and validate an `egress` object (not the whole `channels.config`).
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn parse_and_validate_egress(
    value: &serde_json::Value,
) -> Result<ChannelEgressSpec, ChannelEgressError> {
    if !value.is_object() {
        return Err(ChannelEgressError::new("egress 必须是 JSON 对象"));
    }
    let spec: ChannelEgressSpec = serde_json::from_value(value.clone())
        .map_err(|e| ChannelEgressError::new(format!("egress JSON 反序列化失败: {e}")))?;
    validate_egress_spec(&spec)?;
    Ok(spec)
}

/// Extract `channels.config.egress`. Missing egress is an error (caller may
/// treat empty config as “not a code-free channel”).
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn parse_channel_config_egress(
    channel_config: &serde_json::Value,
) -> Result<ChannelEgressSpec, ChannelEgressError> {
    let Some(egress) = channel_config.get("egress") else {
        return Err(ChannelEgressError::new(
            "channels.config.egress 缺失：免代码通道必须写入 adapter 规格，禁止再落空对象当 HTTP 透传",
        ));
    };
    parse_and_validate_egress(egress)
}

/// If `config.egress` is present, validate it. Absent egress is allowed
/// (microservice channels, incomplete drafts).
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn validate_channel_config_if_egress(
    channel_config: &serde_json::Value,
) -> Result<Option<ChannelEgressSpec>, ChannelEgressError> {
    if channel_config.is_null() {
        return Ok(None);
    }
    let Some(obj) = channel_config.as_object() else {
        return Err(ChannelEgressError::new("channels.config 必须是 JSON 对象"));
    };
    match obj.get("egress") {
        None => Ok(None),
        Some(v) => Ok(Some(parse_and_validate_egress(v)?)),
    }
}

fn is_allowed_http_method(method: &str) -> bool {
    let m = method.trim();
    if m.is_empty() || m.len() > 16 {
        return false;
    }
    m.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-')
}

fn validate_egress_request(
    req: &EgressRequestSpec,
    adapter: AdapterKind,
) -> Result<(), ChannelEgressError> {
    if let Some(ref wrap) = req.wrap
        && !wrap.is_empty()
        && !KNOWN_WRAPS.contains(&wrap.as_str())
    {
        return Err(ChannelEgressError::new(format!(
            "unknown egress.request.wrap '{wrap}': known=[{}]",
            KNOWN_WRAPS.join(", ")
        )));
    }
    if !is_allowed_http_method(&req.method.trim().to_ascii_uppercase()) {
        return Err(ChannelEgressError::new(format!(
            "egress.request.method '{}' 不受支持",
            req.method
        )));
    }
    if !req.path.starts_with('/') && !req.path.starts_with("http") {
        return Err(ChannelEgressError::new(
            "egress.request.path 必须以 / 开头（或为绝对 URL）",
        ));
    }
    match req.body_encoding {
        BodyEncoding::Form if adapter != AdapterKind::HttpJson => {
            return Err(ChannelEgressError::new(
                "egress.request.body_encoding=form 仅支持 adapter=http_json",
            ));
        }
        BodyEncoding::Multipart => {
            validate_multipart_request(req, adapter)?;
        }
        BodyEncoding::None
            if !matches!(adapter, AdapterKind::HttpJson | AdapterKind::HttpEnvelope) =>
        {
            return Err(ChannelEgressError::new(format!(
                "adapter {} requires json body",
                adapter.as_str()
            )));
        }
        BodyEncoding::Json | BodyEncoding::Form | BodyEncoding::None => {}
    }
    if req.body_encoding != BodyEncoding::Multipart && !req.multipart_parts.is_empty() {
        return Err(ChannelEgressError::new(
            "egress.request.multipart_parts 仅在 body_encoding=multipart 时可用",
        ));
    }
    if let Some(ref ct) = req.content_type
        && ct.chars().any(char::is_control)
    {
        return Err(ChannelEgressError::new(
            "egress.request.content_type 含非法控制字符",
        ));
    }
    Ok(())
}

fn validate_multipart_request(
    req: &EgressRequestSpec,
    adapter: AdapterKind,
) -> Result<(), ChannelEgressError> {
    if adapter != AdapterKind::HttpJson {
        return Err(ChannelEgressError::new(
            "egress.request.body_encoding=multipart 仅支持 adapter=http_json",
        ));
    }
    let method = req.method.trim().to_ascii_uppercase();
    if !matches!(method.as_str(), "POST" | "PUT" | "PATCH") {
        return Err(ChannelEgressError::new(format!(
            "egress.request.body_encoding=multipart 仅支持 POST/PUT/PATCH，当前为 '{}'",
            req.method
        )));
    }
    if let Some(ref wrap) = req.wrap {
        let w = wrap.trim();
        if !w.is_empty() && w != WRAP_NONE {
            return Err(ChannelEgressError::new(format!(
                "egress.request.body_encoding=multipart 不支持 egress.request.wrap='{w}'"
            )));
        }
    }
    if req
        .content_type
        .as_deref()
        .is_some_and(|ct| !ct.trim().is_empty())
    {
        return Err(ChannelEgressError::new(
            "egress.request.body_encoding=multipart 不允许手动指定 egress.request.content_type",
        ));
    }
    if let Some(ref headers) = req.headers
        && headers
            .keys()
            .any(|k| k.trim().eq_ignore_ascii_case("content-type"))
    {
        return Err(ChannelEgressError::new(
            "egress.request.body_encoding=multipart 不允许在 egress.request.headers 中设置 Content-Type",
        ));
    }
    if req.multipart_parts.is_empty() || req.multipart_parts.len() > MAX_MULTIPART_PARTS {
        return Err(ChannelEgressError::new(format!(
            "egress.request.multipart_parts 长度必须在 1..={MAX_MULTIPART_PARTS} 之间"
        )));
    }

    let mut seen_names = HashSet::with_capacity(req.multipart_parts.len());
    for (idx, part) in req.multipart_parts.iter().enumerate() {
        validate_multipart_part(idx, part, &mut seen_names)?;
    }
    Ok(())
}

fn validate_multipart_part<'a>(
    idx: usize,
    part: &'a MultipartPartSpec,
    seen_names: &mut HashSet<&'a str>,
) -> Result<(), ChannelEgressError> {
    if part.name.is_empty()
        || part.name.trim().is_empty()
        || part
            .name
            .chars()
            .any(|c| c.is_control() || matches!(c, '"' | '\\' | '\r' | '\n'))
    {
        return Err(ChannelEgressError::new(format!(
            "egress.request.multipart_parts[{idx}].name 非法"
        )));
    }
    if !seen_names.insert(part.name.as_str()) {
        return Err(ChannelEgressError::new(format!(
            "egress.request.multipart_parts 存在重名分片 '{}'",
            part.name
        )));
    }
    crate::json_path::validate_object_field_path(&part.source_field).map_err(|e| {
        ChannelEgressError::new(format!(
            "egress.request.multipart_parts[{idx}].source_field 非法: {e}"
        ))
    })?;
    match part.kind {
        MultipartPartKind::Text => {
            if part.filename_field.is_some()
                || part.default_filename.is_some()
                || part.content_type.is_some()
            {
                return Err(ChannelEgressError::new(format!(
                    "egress.request.multipart_parts[{idx}] 类型为 text，不允许设置 filename_field / default_filename / content_type"
                )));
            }
        }
        MultipartPartKind::FileBase64 => {
            validate_multipart_file_part(idx, part)?;
        }
    }
    Ok(())
}

fn validate_multipart_file_part(
    idx: usize,
    part: &MultipartPartSpec,
) -> Result<(), ChannelEgressError> {
    if let Some(ref f) = part.filename_field {
        if f.trim().is_empty() {
            return Err(ChannelEgressError::new(format!(
                "egress.request.multipart_parts[{idx}].filename_field 不能为空"
            )));
        }
        crate::json_path::validate_object_field_path(f).map_err(|e| {
            ChannelEgressError::new(format!(
                "egress.request.multipart_parts[{idx}].filename_field 非法: {e}"
            ))
        })?;
    }
    if let Some(ref df) = part.default_filename {
        let trimmed = df.trim();
        if trimmed.is_empty()
            || trimmed == "."
            || trimmed == ".."
            || df
                .chars()
                .any(|c| c.is_control() || matches!(c, '/' | '\\' | '"' | '\r' | '\n'))
        {
            return Err(ChannelEgressError::new(format!(
                "egress.request.multipart_parts[{idx}].default_filename 非法"
            )));
        }
    }
    if let Some(ref ct) = part.content_type {
        let trimmed = ct.trim();
        if trimmed.is_empty()
            || !trimmed.contains('/')
            || trimmed.starts_with('/')
            || trimmed.ends_with('/')
            || ct.chars().any(|c| {
                c.is_control() || c.is_whitespace() || matches!(c, '"' | ';' | '\r' | '\n')
            })
        {
            return Err(ChannelEgressError::new(format!(
                "egress.request.multipart_parts[{idx}].content_type 非法"
            )));
        }
    }
    Ok(())
}

fn validate_egress_auth(auth: &AuthSpec, adapter: AdapterKind) -> Result<(), ChannelEgressError> {
    let profile = auth.profile_kind()?;
    if let Some(ref inv) = auth.invalidation {
        validate_auth_invalidation(inv, profile, adapter)?;
    }
    if let Some(ref url) = auth.token_url
        && !url.trim().is_empty()
    {
        validate_outbound_url(url.trim(), "egress.auth.token_url")?;
    }
    if profile.uses_ticket() {
        let token_loc = auth
            .token_url
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(auth.token_path.as_deref().filter(|s| !s.trim().is_empty()));
        if token_loc.is_none() {
            return Err(ChannelEgressError::new(
                "egress.auth 换票 profile 需要 token_url 或 token_path",
            ));
        }
    }
    if profile.needs_http_challenge_or_sign()
        && matches!(adapter, AdapterKind::Grpc | AdapterKind::WsUnary)
    {
        return Err(ChannelEgressError::new(format!(
            "egress.auth.profile={} 仅支持 HTTP 适配器",
            profile.as_str()
        )));
    }
    if profile == AuthProfile::AwsSigV4 {
        let aws = auth.aws.as_ref().ok_or_else(|| {
            ChannelEgressError::new("egress.auth.profile=aws_sigv4 需要 aws.region 与 aws.service")
        })?;
        if aws.region.trim().is_empty() || aws.service.trim().is_empty() {
            return Err(ChannelEgressError::new(
                "egress.auth.aws.region 与 aws.service 必填",
            ));
        }
    }
    if profile == AuthProfile::Jwt {
        let algo = auth
            .jwt
            .as_ref()
            .map(|j| j.algorithm.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("HS256");
        if !matches!(
            algo,
            "HS256" | "HS384" | "HS512" | "RS256" | "RS384" | "RS512"
        ) {
            return Err(ChannelEgressError::new(format!(
                "egress.auth.jwt.algorithm '{algo}' 不受支持"
            )));
        }
    }
    if profile == AuthProfile::Digest {
        let algo = auth
            .digest
            .as_ref()
            .map(|d| d.algorithm.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("MD5");
        if !matches!(algo, "MD5" | "SHA-256" | "SHA256") {
            return Err(ChannelEgressError::new(format!(
                "egress.auth.digest.algorithm '{algo}' 不受支持"
            )));
        }
    }
    if profile == AuthProfile::Hawk {
        let algo = auth
            .hawk
            .as_ref()
            .map(|h| h.algorithm.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("sha256");
        if !algo.eq_ignore_ascii_case("sha256") {
            return Err(ChannelEgressError::new(format!(
                "egress.auth.hawk.algorithm '{algo}' 仅支持 sha256"
            )));
        }
    }
    if let Some(ref inject) = auth.inject {
        let to = inject.to.trim();
        if !matches!(to, "header" | "query" | "metadata" | "first_frame" | "") {
            return Err(ChannelEgressError::new(format!(
                "unknown egress.auth.inject.to '{to}'"
            )));
        }
    }
    Ok(())
}

/// 各适配器必填矩阵（与工作台 Body 表单 / 发布门控同源）：
/// - `http_json`：无额外适配器块
/// - `http_envelope`：`operation` + `request.wrap` + `response.unwrap`
/// - `jsonrpc`：`operation`（= JSON-RPC method；`id` 由运行时 `request_id` 自动填）
/// - `soap_xml`：`operation`（= 信封操作元素 / 默认 `SOAPAction`）+ `soap` 对象
/// - `ws_unary`：`operation` + `request.wrap` + `ws.path`；`ws.auth_in` 可选但取值闭集
/// - `graphql`：`graphql.document`
/// - `grpc`：`artifact_id`
/// - `job_poll`：`job_poll.{query_path,job_id_jsonpath}`（submit-only；无轮询间隔字段）
/// - `sign_form`：仅 `operation`（算法在 crypto）
fn validate_adapter_options(
    spec: &ChannelEgressSpec,
    adapter: AdapterKind,
) -> Result<(), ChannelEgressError> {
    match adapter {
        AdapterKind::Graphql => validate_graphql_options(spec),
        AdapterKind::Grpc => validate_grpc_options(spec),
        AdapterKind::JobPoll => validate_job_poll_options(spec),
        AdapterKind::HttpEnvelope => validate_http_envelope_options(spec),
        AdapterKind::SoapXml => validate_soap_options(spec),
        AdapterKind::WsUnary => validate_ws_unary_options(spec),
        // Jsonrpc：method = operation；id = request_id（runtime）。
        // SignForm：算法权威在 egress.crypto。
        AdapterKind::HttpJson | AdapterKind::Jsonrpc | AdapterKind::SignForm => Ok(()),
    }
}

fn validate_graphql_options(spec: &ChannelEgressSpec) -> Result<(), ChannelEgressError> {
    let doc = spec.graphql.as_ref().map_or("", |g| g.document.trim());
    if doc.is_empty() {
        return Err(ChannelEgressError::new(
            "egress.adapter=graphql 需要 graphql.document",
        ));
    }
    Ok(())
}

fn validate_grpc_options(spec: &ChannelEgressSpec) -> Result<(), ChannelEgressError> {
    let id = spec.artifact_id.as_deref().map_or("", str::trim);
    if id.is_empty() {
        return Err(ChannelEgressError::new(
            "egress.adapter=grpc 需要 egress.artifact_id（FileDescriptorSet）",
        ));
    }
    Ok(())
}

fn validate_job_poll_options(spec: &ChannelEgressSpec) -> Result<(), ChannelEgressError> {
    let jp = spec
        .job_poll
        .as_ref()
        .ok_or_else(|| ChannelEgressError::new("egress.adapter=job_poll 需要 job_poll 对象"))?;
    if jp.query_path.trim().is_empty() {
        return Err(ChannelEgressError::new("job_poll.query_path 不能为空"));
    }
    if jp.job_id_jsonpath.trim().is_empty() {
        return Err(ChannelEgressError::new("job_poll.job_id_jsonpath 不能为空"));
    }
    Ok(())
}

fn validate_http_envelope_options(spec: &ChannelEgressSpec) -> Result<(), ChannelEgressError> {
    let wrap = spec.request.wrap.as_deref().map_or("", str::trim);
    if wrap.is_empty() {
        return Err(ChannelEgressError::new(
            "egress.adapter=http_envelope 需要 request.wrap",
        ));
    }
    let unwrap = spec
        .response
        .as_ref()
        .and_then(|r| r.unwrap.as_deref())
        .map_or("", str::trim);
    if unwrap.is_empty() {
        return Err(ChannelEgressError::new(
            "egress.adapter=http_envelope 需要 response.unwrap",
        ));
    }
    Ok(())
}

fn validate_soap_options(spec: &ChannelEgressSpec) -> Result<(), ChannelEgressError> {
    if spec.soap.is_none() {
        return Err(ChannelEgressError::new(
            "egress.adapter=soap_xml 需要 soap 对象（可含 field_map / number_fields）",
        ));
    }
    Ok(())
}

fn validate_ws_unary_options(spec: &ChannelEgressSpec) -> Result<(), ChannelEgressError> {
    let ws = spec
        .ws
        .as_ref()
        .ok_or_else(|| ChannelEgressError::new("egress.adapter=ws_unary 需要 ws 对象"))?;
    let path = ws.path.as_deref().map_or("", str::trim);
    if path.is_empty() {
        return Err(ChannelEgressError::new("ws.path 不能为空"));
    }
    let wrap = spec.request.wrap.as_deref().map_or("", str::trim);
    if wrap.is_empty() {
        return Err(ChannelEgressError::new(
            "egress.adapter=ws_unary 需要 request.wrap",
        ));
    }
    if let Some(ref auth_in) = ws.auth_in {
        for loc in auth_in {
            if !matches!(loc.as_str(), "header" | "query" | "first_frame") {
                return Err(ChannelEgressError::new(format!(
                    "unknown ws.auth_in '{loc}'"
                )));
            }
        }
    }
    Ok(())
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn validate_egress_spec(spec: &ChannelEgressSpec) -> Result<(), ChannelEgressError> {
    let adapter = spec.adapter_kind()?;
    validate_outbound_url(spec.base_url.trim(), "egress.base_url")?;
    if let Some(ms) = spec.timeout_ms
        && ms == 0
    {
        return Err(ChannelEgressError::new("egress.timeout_ms 必须大于 0"));
    }
    validate_egress_request(&spec.request, adapter)?;
    if let Some(ref auth) = spec.auth {
        validate_egress_auth(auth, adapter)?;
    }

    if spec.request.body_encoding == BodyEncoding::Multipart {
        if spec.crypto.is_some() {
            return Err(ChannelEgressError::new(
                "egress.request.body_encoding=multipart 不支持与 egress.crypto 同时开启",
            ));
        }
        if let Some(ref auth) = spec.auth {
            let profile = auth.profile_kind()?;
            if matches!(profile, AuthProfile::GrpcMetadata | AuthProfile::SignForm) {
                return Err(ChannelEgressError::new(format!(
                    "egress.request.body_encoding=multipart 不支持 auth.profile={}",
                    profile.as_str()
                )));
            }
            if let Some(ref inject) = auth.inject {
                let to = inject.to.trim();
                if !matches!(to, "" | "header" | "query") {
                    return Err(ChannelEgressError::new(format!(
                        "egress.request.body_encoding=multipart 不支持 auth.inject.to='{to}'"
                    )));
                }
                if matches!(to, "" | "header")
                    && inject.key.trim().eq_ignore_ascii_case("content-type")
                {
                    return Err(ChannelEgressError::new(
                        "egress.request.body_encoding=multipart 不允许 auth.inject 覆盖 Content-Type",
                    ));
                }
            }
        }
    }

    if adapter.requires_operation() {
        let op = spec.operation.as_deref().map_or("", str::trim);
        if op.is_empty() {
            return Err(ChannelEgressError::new(format!(
                "egress.adapter={} 需要 egress.operation",
                adapter.as_str()
            )));
        }
    }

    validate_egress_crypto(spec.crypto.as_ref())?;
    if let Some(ref tls) = spec.tls {
        tls.validate("egress.tls")
            .map_err(ChannelEgressError::new)?;
    }
    validate_adapter_options(spec, adapter)
}

fn validate_egress_crypto(
    crypto: Option<&UpstreamCryptoProfile>,
) -> Result<(), ChannelEgressError> {
    let Some(profile) = crypto else {
        return Ok(());
    };
    profile
        .validate(AlgorithmRegistry::global())
        .map_err(|e| ChannelEgressError::new(format!("egress.crypto 校验失败: {e}")))
}

fn validate_outbound_url(raw: &str, field: &str) -> Result<(), ChannelEgressError> {
    let ok_scheme = raw.starts_with("http://")
        || raw.starts_with("https://")
        || raw.starts_with("ws://")
        || raw.starts_with("wss://");
    if !ok_scheme {
        return Err(ChannelEgressError::new(format!(
            "{field} 必须是 http(s):// 或 ws(s):// URL"
        )));
    }
    let rest = raw
        .split_once("://")
        .map_or("", |(_, r)| r)
        .trim_start_matches('/');
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.split('@').next_back().unwrap_or(host);
    let host = host.split('%').next().unwrap_or(host);
    if host.is_empty() || host.starts_with(':') {
        return Err(ChannelEgressError::new(format!("{field} 缺少 host")));
    }
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ChannelEgressError::new(format!("{field} 含非法空白字符")));
    }
    Ok(())
}

/// Merge `egress` into an existing channel config object, preserving
/// `rate_limit_*` and other sibling keys.
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn upsert_egress_in_channel_config(
    existing: &serde_json::Value,
    egress: &ChannelEgressSpec,
) -> Result<serde_json::Value, ChannelEgressError> {
    let mut obj = match existing {
        serde_json::Value::Object(map) => map.clone(),
        serde_json::Value::Null => serde_json::Map::new(),
        _ => {
            return Err(ChannelEgressError::new(
                "channels.config 必须是 JSON 对象才能写入 egress",
            ));
        }
    };
    let egress_val = serde_json::to_value(egress)
        .map_err(|e| ChannelEgressError::new(format!("serialize egress: {e}")))?;
    obj.insert("egress".into(), egress_val);
    Ok(serde_json::Value::Object(obj))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn egress_with_invalidation(
        adapter: &str,
        profile: &str,
        inv: &serde_json::Value,
    ) -> serde_json::Value {
        let mut auth = serde_json::json!({
            "profile": profile,
            "token_url": "https://idp.example/token",
            "invalidation": inv,
        });
        if profile == "none" {
            auth.as_object_mut().unwrap().remove("token_url");
        }
        serde_json::json!({
            "adapter": adapter,
            "base_url": "https://up.example",
            "operation": "demo.op",
            "request": {"method": "POST", "path": "/rpc", "body_encoding": "json", "wrap": "none"},
            "ws": {"path": "/ws"},
            "auth": auth,
        })
    }

    #[test]
    fn invalidation_omitted_is_none_and_default_is_401() {
        let v = serde_json::json!({
            "adapter": "http_json",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/", "body_encoding": "json"},
            "auth": {"profile": "oauth_cc_form", "token_url": "https://idp.example/token"}
        });
        let spec = parse_and_validate_egress(&v).unwrap();
        assert!(spec.auth.as_ref().unwrap().invalidation.is_none());
        assert_eq!(AuthInvalidationSpec::default().http_status, vec![401]);
        let parsed: AuthInvalidationSpec = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(parsed, AuthInvalidationSpec::default());
    }

    #[test]
    fn invalidation_explicit_empty_status_allowed() {
        let v = egress_with_invalidation(
            "http_json",
            "oauth_cc_form",
            &serde_json::json!({"http_status": []}),
        );
        let spec = parse_and_validate_egress(&v).unwrap();
        assert_eq!(
            spec.auth.unwrap().invalidation.unwrap().http_status,
            Vec::<u16>::new()
        );
    }

    #[test]
    fn invalidation_status_range_and_duplicates_rejected() {
        let v = egress_with_invalidation(
            "http_json",
            "oauth_cc_form",
            &serde_json::json!({"http_status": [200]}),
        );
        assert!(
            parse_and_validate_egress(&v)
                .unwrap_err()
                .to_string()
                .contains("400..=599")
        );
        let v = egress_with_invalidation(
            "http_json",
            "oauth_cc_form",
            &serde_json::json!({"http_status": [401, 401]}),
        );
        assert!(
            parse_and_validate_egress(&v)
                .unwrap_err()
                .to_string()
                .contains("重复")
        );
    }

    #[test]
    fn invalidation_jsonrpc_codes_only_for_jsonrpc() {
        let inv = serde_json::json!({"jsonrpc_codes": [-32001]});
        let v = egress_with_invalidation("http_json", "oauth_cc_form", &inv);
        assert!(
            parse_and_validate_egress(&v)
                .unwrap_err()
                .to_string()
                .contains("仅用于 jsonrpc")
        );
        let v = egress_with_invalidation("jsonrpc", "oauth_cc_form", &inv);
        let spec = parse_and_validate_egress(&v).unwrap();
        assert_eq!(
            spec.auth.unwrap().invalidation.unwrap().jsonrpc_codes,
            vec![-32001]
        );
    }

    #[test]
    fn invalidation_ws_close_only_for_ws_unary() {
        let inv = serde_json::json!({"ws_close_before_reply": true});
        let v = egress_with_invalidation("http_json", "oauth_cc_form", &inv);
        assert!(
            parse_and_validate_egress(&v)
                .unwrap_err()
                .to_string()
                .contains("仅用于 ws_unary")
        );
        let mut v = egress_with_invalidation("ws_unary", "oauth_cc_form", &inv);
        v["request"]["wrap"] = serde_json::json!("method_biz_content");
        v["request"]["method"] = serde_json::json!("GET");
        let spec = parse_and_validate_egress(&v).unwrap();
        assert!(
            spec.auth
                .unwrap()
                .invalidation
                .unwrap()
                .ws_close_before_reply
        );
    }

    #[test]
    fn invalidation_body_match_validated() {
        let v = egress_with_invalidation(
            "http_json",
            "oauth_cc_form",
            &serde_json::json!({"body_match": [{"path": "$.code", "equals": []}]}),
        );
        assert!(
            parse_and_validate_egress(&v)
                .unwrap_err()
                .to_string()
                .contains("equals")
        );
        let v = egress_with_invalidation(
            "http_json",
            "oauth_cc_form",
            &serde_json::json!({"body_match": [{"path": "code", "equals": ["X"]}]}),
        );
        assert!(
            parse_and_validate_egress(&v)
                .unwrap_err()
                .to_string()
                .contains("path")
        );
        let v = egress_with_invalidation(
            "http_json",
            "oauth_cc_form",
            &serde_json::json!({"body_match": [{"path": "$.code", "equals": ["TOKEN_EXPIRED"]}]}),
        );
        assert!(parse_and_validate_egress(&v).is_ok());
    }

    #[test]
    fn invalidation_unknown_field_rejected() {
        let v = egress_with_invalidation(
            "http_json",
            "oauth_cc_form",
            &serde_json::json!({"retry": 1}),
        );
        assert!(parse_and_validate_egress(&v).is_err());
    }

    #[test]
    fn invalidation_rejected_for_profile_none() {
        let v = egress_with_invalidation("http_json", "none", &serde_json::json!({}));
        assert!(
            parse_and_validate_egress(&v)
                .unwrap_err()
                .to_string()
                .contains("profile=none")
        );
    }

    #[test]
    fn invalidation_round_trips_and_survives_sanitize() {
        let inv = AuthInvalidationSpec {
            http_status: vec![401, 419],
            jsonrpc_codes: vec![],
            body_match: vec![BodyMatchRule {
                path: "$.code".into(),
                equals: vec![serde_json::json!("TOKEN_EXPIRED")],
            }],
            ws_close_before_reply: false,
        };
        let auth = AuthSpec {
            profile: AUTH_API_KEY.into(),
            invalidation: Some(inv.clone()),
            ..Default::default()
        };
        let back: AuthSpec = serde_json::from_value(serde_json::to_value(&auth).unwrap()).unwrap();
        assert_eq!(back, auth);
        let sanitized = sanitize_auth_spec(auth).unwrap();
        assert_eq!(sanitized.invalidation, Some(inv));
    }

    #[test]
    fn invalidation_for_adapter_drops_inapplicable_fields() {
        let inv = AuthInvalidationSpec {
            jsonrpc_codes: vec![-32001],
            ws_close_before_reply: true,
            ..Default::default()
        };
        let http = inv.clone().for_adapter(AdapterKind::HttpJson);
        assert_eq!(http.jsonrpc_codes, Vec::<i64>::new());
        assert!(!http.ws_close_before_reply);
        let rpc = inv.clone().for_adapter(AdapterKind::Jsonrpc);
        assert_eq!(rpc.jsonrpc_codes, vec![-32001]);
        assert!(!rpc.ws_close_before_reply);
        let ws = inv.for_adapter(AdapterKind::WsUnary);
        assert_eq!(ws.jsonrpc_codes, Vec::<i64>::new());
        assert!(ws.ws_close_before_reply);
    }

    #[test]
    fn rejects_unknown_adapter() {
        let v = serde_json::json!({"adapter": "ftp", "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/", "body_encoding": "json"}});
        let err = parse_and_validate_egress(&v).unwrap_err().to_string();
        assert!(err.contains("unknown egress.adapter"));
    }

    #[test]
    fn http_json_ok_without_operation() {
        let v = serde_json::json!({
            "adapter": "http_json",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/v1/search", "body_encoding": "json"}
        });
        let spec = parse_and_validate_egress(&v).unwrap();
        assert_eq!(spec.adapter_kind().unwrap(), AdapterKind::HttpJson);
    }

    #[test]
    fn envelope_requires_operation() {
        let v = serde_json::json!({"adapter": "http_envelope", "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/", "body_encoding": "json"}});
        let err = parse_and_validate_egress(&v).unwrap_err().to_string();
        assert!(err.contains("operation"));
    }

    #[test]
    fn envelope_requires_wrap_and_unwrap() {
        let missing_wrap = serde_json::json!({
            "adapter": "http_envelope",
            "operation": "pay",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/", "body_encoding": "json"},
            "response": {"unwrap": "$.data"}
        });
        let err = parse_and_validate_egress(&missing_wrap)
            .unwrap_err()
            .to_string();
        assert!(err.contains("request.wrap"), "{err}");

        let missing_unwrap = serde_json::json!({
            "adapter": "http_envelope",
            "operation": "pay",
            "base_url": "https://up.example",
            "request": {
                "method": "POST", "path": "/", "body_encoding": "json",
                "wrap": "method_biz_content"
            }
        });
        let err = parse_and_validate_egress(&missing_unwrap)
            .unwrap_err()
            .to_string();
        assert!(err.contains("response.unwrap"), "{err}");

        let ok = serde_json::json!({
            "adapter": "http_envelope",
            "operation": "pay",
            "base_url": "https://up.example",
            "request": {
                "method": "POST", "path": "/", "body_encoding": "json",
                "wrap": "method_biz_content"
            },
            "response": {"unwrap": "$.data"}
        });
        parse_and_validate_egress(&ok).unwrap();
    }

    #[test]
    fn soap_requires_soap_object() {
        let v = serde_json::json!({
            "adapter": "soap_xml",
            "operation": "RenderPhoto",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/soap", "body_encoding": "json"}
        });
        let err = parse_and_validate_egress(&v).unwrap_err().to_string();
        assert!(err.contains("soap"), "{err}");

        let ok = serde_json::json!({
            "adapter": "soap_xml",
            "operation": "RenderPhoto",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/soap", "body_encoding": "json"},
            "soap": {"field_map": {"scene": "Scene"}}
        });
        parse_and_validate_egress(&ok).unwrap();
    }

    #[test]
    fn ws_unary_requires_path_and_wrap() {
        let missing = serde_json::json!({
            "adapter": "ws_unary",
            "operation": "ping",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/ws", "body_encoding": "json"}
        });
        let err = parse_and_validate_egress(&missing).unwrap_err().to_string();
        assert!(err.contains("ws"), "{err}");

        let no_path = serde_json::json!({
            "adapter": "ws_unary",
            "operation": "ping",
            "base_url": "https://up.example",
            "request": {
                "method": "POST", "path": "/ws", "body_encoding": "json",
                "wrap": "none"
            },
            "ws": {}
        });
        let err = parse_and_validate_egress(&no_path).unwrap_err().to_string();
        assert!(err.contains("ws.path"), "{err}");

        let ok = serde_json::json!({
            "adapter": "ws_unary",
            "operation": "ping",
            "base_url": "https://up.example",
            "request": {
                "method": "POST", "path": "/ws", "body_encoding": "json",
                "wrap": "none"
            },
            "ws": {"path": "/ws/v1", "auth_in": ["header"]}
        });
        parse_and_validate_egress(&ok).unwrap();
    }

    #[test]
    fn jsonrpc_requires_operation_only() {
        let missing = serde_json::json!({
            "adapter": "jsonrpc",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/rpc", "body_encoding": "json"}
        });
        let err = parse_and_validate_egress(&missing).unwrap_err().to_string();
        assert!(err.contains("operation"), "{err}");

        let ok = serde_json::json!({
            "adapter": "jsonrpc",
            "operation": "sum",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/rpc", "body_encoding": "json"}
        });
        parse_and_validate_egress(&ok).unwrap();
    }

    #[test]
    fn missing_egress_on_channel_config() {
        let cfg = serde_json::json!({"rate_limit_mode": "reject"});
        let err = parse_channel_config_egress(&cfg).unwrap_err().to_string();
        assert!(err.contains("egress"));
    }

    #[test]
    fn upsert_preserves_rate_limit() {
        let existing = serde_json::json!({"rate_limit_mode": "reject"});
        let spec = ChannelEgressSpec {
            adapter: ADAPTER_HTTP_JSON.into(),
            base_url: "https://up.example".into(),
            request: EgressRequestSpec {
                method: "POST".into(),
                path: "/x".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let merged = upsert_egress_in_channel_config(&existing, &spec).unwrap();
        assert_eq!(merged["rate_limit_mode"], "reject");
        assert_eq!(merged["egress"]["adapter"], "http_json");
    }

    #[test]
    fn rejects_bad_url() {
        let v = serde_json::json!({
            "adapter": "http_json",
            "base_url": "not-a-url",
            "request": {"method": "POST", "path": "/", "body_encoding": "json"}
        });
        let err = parse_and_validate_egress(&v).unwrap_err().to_string();
        assert!(err.contains("http"));
    }

    #[test]
    fn missing_required_fields_rejected() {
        for v in [
            serde_json::json!({"adapter": "http_json",
                "request": {"method": "POST", "path": "/", "body_encoding": "json"}}),
            serde_json::json!({"adapter": "http_json", "base_url": "https://up.example"}),
            serde_json::json!({"adapter": "http_json", "base_url": "https://up.example",
                "request": {"method": "POST", "body_encoding": "json"}}),
            serde_json::json!({"adapter": "http_json", "base_url": "https://up.example",
                "request": {"method": "POST", "path": "/"}}),
        ] {
            assert!(parse_and_validate_egress(&v).is_err(), "{v}");
        }
    }

    #[test]
    fn unknown_field_rejected() {
        let v = serde_json::json!({
            "adapter": "http_json",
            "base_url": "https://up.example",
            "path_prefix": "/x",
            "request": {"method": "POST", "path": "/", "body_encoding": "json"}
        });
        let err = parse_and_validate_egress(&v).unwrap_err().to_string();
        assert!(err.contains("unknown field"), "{err}");
    }

    #[test]
    fn body_encoding_form_ok_on_http_json() {
        let v = serde_json::json!({
            "adapter": "http_json",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/", "body_encoding": "form"}
        });
        parse_and_validate_egress(&v).unwrap();
    }

    #[test]
    fn body_encoding_form_rejected_on_graphql() {
        let v = serde_json::json!({
            "adapter": "graphql",
            "operation": "Q",
            "graphql": {"document": "query Q { x }"},
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/", "body_encoding": "form"}
        });
        let err = parse_and_validate_egress(&v).unwrap_err().to_string();
        assert!(err.contains("form"));
    }

    #[test]
    fn body_encoding_none_rejected_on_sign_form() {
        let v = serde_json::json!({
            "adapter": "sign_form",
            "operation": "pay",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/", "body_encoding": "none"}
        });
        let err = parse_and_validate_egress(&v).unwrap_err().to_string();
        assert!(err.contains("requires json body"));
    }

    #[test]
    fn content_type_rejects_crlf() {
        let v = serde_json::json!({
            "adapter": "http_json",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/", "body_encoding": "json",
                "content_type": "application/json\r\nX-Inject: 1"}
        });
        let err = parse_and_validate_egress(&v).unwrap_err().to_string();
        assert!(err.contains("content_type"));
    }

    #[test]
    fn parses_new_auth_profiles() {
        for name in [
            AUTH_BEARER,
            AUTH_JWT,
            AUTH_DIGEST,
            AUTH_AWS_SIGV4,
            AUTH_HAWK,
        ] {
            assert_eq!(AuthProfile::parse(name).unwrap().as_str(), name);
        }
    }

    #[test]
    fn rejects_inject_to_body() {
        let v = serde_json::json!({
            "adapter": "http_json",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/", "body_encoding": "json"},
            "auth": {
                "profile": "api_key",
                "inject": {"to": "body", "key": "token", "format": "{}"}
            }
        });
        let err = parse_and_validate_egress(&v).unwrap_err().to_string();
        assert!(err.contains("inject.to"), "{err}");
    }

    #[test]
    fn sanitize_basic_drops_token_url() {
        let spec = AuthSpec {
            profile: AUTH_BASIC.into(),
            token_url: Some("https://idp.example/token".into()),
            inject: Some(AuthInjectSpec::default()),
            ..Default::default()
        };
        let out = sanitize_auth_spec(spec).expect("basic keeps auth");
        assert_eq!(out.profile, AUTH_BASIC);
        assert!(out.token_url.is_none());
        assert!(out.inject.is_none());
    }

    #[test]
    fn sanitize_none_removes_auth() {
        let spec = AuthSpec {
            profile: AUTH_NONE.into(),
            token_url: Some("https://idp.example/token".into()),
            ..Default::default()
        };
        assert!(sanitize_auth_spec(spec).is_none());
    }

    #[test]
    fn digest_rejected_on_grpc() {
        let v = serde_json::json!({
            "adapter": "grpc",
            "operation": "pkg.Svc/M",
            "artifact_id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/", "body_encoding": "json"},
            "auth": {"profile": "digest"}
        });
        let err = parse_and_validate_egress(&v).unwrap_err().to_string();
        assert!(err.contains("HTTP"), "{err}");
    }

    #[test]
    fn aws_requires_region_and_service() {
        let v = serde_json::json!({
            "adapter": "http_json",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/", "body_encoding": "json"},
            "auth": {"profile": "aws_sigv4"}
        });
        let err = parse_and_validate_egress(&v).unwrap_err().to_string();
        assert!(err.contains("aws"), "{err}");
    }

    #[test]
    fn crypto_absent_equals_none_roundtrip() {
        let v = serde_json::json!({
            "adapter": "http_json",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/v1", "body_encoding": "json"}
        });
        let spec = parse_and_validate_egress(&v).unwrap();
        assert!(spec.crypto.is_none());
        let out = serde_json::to_value(&spec).unwrap();
        assert!(out.get("crypto").is_none());
    }

    #[test]
    fn crypto_sign_only_hmac_sm3_ok() {
        let v = serde_json::json!({
            "adapter": "http_json",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/", "body_encoding": "json"},
            "crypto": {
                "version": 1,
                "order": "sign_only",
                "sign": {"alg": "hmac-sm3"},
                "canon": "sorted_kv",
                "encodings": {
                    "payload": "base64",
                    "signature": {"hex": {"case": "lower"}},
                    "iv": "base64"
                },
                "iv": "random",
                "scope": "whole_body",
                "allow_insecure": false
            }
        });
        let spec = parse_and_validate_egress(&v).unwrap();
        let crypto = spec.crypto.as_ref().expect("crypto");
        assert_eq!(crypto.order, mazbri_crypto::CryptoOrder::SignOnly);
        assert_eq!(
            crypto.sign.as_ref().unwrap().alg,
            mazbri_crypto::AlgorithmId::HmacSm3
        );
        let again =
            serde_json::from_value::<ChannelEgressSpec>(serde_json::to_value(&spec).unwrap())
                .unwrap();
        assert_eq!(again.crypto, spec.crypto);
    }

    #[test]
    fn crypto_encrypt_then_sign_order_ok() {
        let v = serde_json::json!({
            "adapter": "sign_form",
            "operation": "pay",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/", "body_encoding": "json"},
            "sign_form": {"sign_type": "HMAC-SM3"},
            "crypto": {
                "version": 1,
                "order": "encrypt_then_sign",
                "sign": {"alg": "hmac-sm3"},
                "crypt": {"alg": "sm4-cbc-pkcs7"},
                "canon": "sorted_kv",
                "encodings": {
                    "payload": {"hex": {"case": "lower"}},
                    "signature": "base64",
                    "iv": "base64"
                },
                "slots": [
                    {"role": "sign", "location": "form", "name": "sign"},
                    {"role": "cipher", "location": "form", "name": "biz_content"}
                ],
                "iv": "random",
                "scope": "whole_body"
            }
        });
        parse_and_validate_egress(&v).unwrap();
    }

    #[test]
    fn crypto_rejects_legacy_without_allow_insecure() {
        let v = serde_json::json!({
            "adapter": "http_json",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/", "body_encoding": "json"},
            "crypto": {
                "version": 1,
                "order": "encrypt_then_sign",
                "sign": {"alg": "hmac-sha256"},
                "crypt": {"alg": "aes-128-ecb"},
                "canon": "raw",
                "encodings": {
                    "payload": "base64",
                    "signature": "base64",
                    "iv": "base64"
                },
                "iv": "random",
                "scope": "whole_body",
                "allow_insecure": false
            }
        });
        let err = parse_and_validate_egress(&v).unwrap_err().to_string();
        assert!(err.contains("egress.crypto"), "{err}");
        assert!(
            err.contains("legacy") || err.contains("allow_insecure"),
            "{err}"
        );
    }

    #[test]
    fn crypto_rejects_order_mismatch_sign_only_with_crypt() {
        let v = serde_json::json!({
            "adapter": "http_json",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/", "body_encoding": "json"},
            "crypto": {
                "version": 1,
                "order": "sign_only",
                "sign": {"alg": "hmac-sha256"},
                "crypt": {"alg": "aes-256-gcm"},
                "canon": "raw",
                "encodings": {
                    "payload": "base64",
                    "signature": "base64",
                    "iv": "base64"
                },
                "iv": "random",
                "scope": "whole_body"
            }
        });
        let err = parse_and_validate_egress(&v).unwrap_err().to_string();
        assert!(err.contains("egress.crypto"), "{err}");
        assert!(
            err.contains("must not set crypt") || err.contains("invalid profile"),
            "{err}"
        );
    }

    #[test]
    fn sign_form_sign_type_no_longer_hmac_only() {
        let v = serde_json::json!({
            "adapter": "sign_form",
            "operation": "pay",
            "base_url": "https://up.example",
            "request": {"method": "POST", "path": "/", "body_encoding": "json"},
            "sign_form": {"sign_type": "hmac-sm3"}
        });
        parse_and_validate_egress(&v).unwrap();
    }

    #[test]
    fn auth_skip_preserves_explicit_profile_while_none_stays_undeclared() {
        assert!(profile_is_undeclared(None));
        assert!(profile_is_undeclared(Some("")));
        assert!(profile_is_undeclared(Some(AUTH_NONE)));
        assert!(!profile_is_undeclared(Some(AUTH_SKIP)));

        let skipped = sanitize_auth_spec(AuthSpec {
            profile: AUTH_SKIP.into(),
            token_url: Some("https://idp.example/token".into()),
            ..Default::default()
        })
        .expect("skip auth spec must be retained");
        assert_eq!(skipped.profile, AUTH_SKIP);
        assert!(skipped.token_url.is_none());

        let inv = AuthInvalidationSpec {
            http_status: vec![401],
            ..Default::default()
        };
        assert!(validate_auth_invalidation(&inv, AuthProfile::Skip, AdapterKind::HttpJson).is_ok());
        assert!(
            validate_auth_invalidation(&inv, AuthProfile::None, AdapterKind::HttpJson).is_err()
        );
    }

    #[test]
    fn egress_tls_validation_and_secret_roundtrip() {
        let missing_key = serde_json::json!({
            "adapter": "http_json",
            "base_url": "https://up.example",
            "request": {"method": "GET", "path": "/health", "body_encoding": "none"},
            "tls": {"client_cert": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----"}
        });
        let err = parse_and_validate_egress(&missing_key)
            .unwrap_err()
            .to_string();
        assert!(err.contains("必须同时提供"), "{err}");

        let valid = serde_json::json!({
            "adapter": "http_json",
            "base_url": "https://up.example",
            "request": {"method": "GET", "path": "/health", "body_encoding": "none"},
            "tls": {
                "insecure_skip_verify": true,
                "ca_cert": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----",
                "client_cert": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----",
                "client_key": "-----BEGIN PRIVATE KEY-----\nMIIE\n-----END PRIVATE KEY-----"
            }
        });
        let _kr = crate::crypto::supplier_secrets::install_deterministic_test_keyring();
        let spec = parse_and_validate_egress(&valid).unwrap();
        let encrypted = spec.encrypt_secrets_for_storage().unwrap();
        let stored_key = encrypted
            .tls
            .as_ref()
            .unwrap()
            .client_key
            .as_deref()
            .unwrap();
        assert!(stored_key.starts_with("enc:v3:v1:aes-256-gcm:"));

        let chan_cfg = serde_json::json!({ "egress": &encrypted });
        let masked = mask_channel_config_secrets(chan_cfg.clone());
        assert_eq!(masked["egress"]["tls"]["client_key"], "••••••••");

        let mut merged = masked;
        merge_channel_config_secrets(&mut merged, &chan_cfg);
        assert_eq!(merged["egress"]["tls"]["client_key"], stored_key);

        let decrypted = encrypted.decrypt_secrets_for_runtime().unwrap();
        assert_eq!(
            decrypted.tls.unwrap().client_key.as_deref(),
            Some("-----BEGIN PRIVATE KEY-----\nMIIE\n-----END PRIVATE KEY-----")
        );
    }

    fn sample_multipart_egress() -> serde_json::Value {
        serde_json::json!({
            "adapter": "http_json",
            "base_url": "https://up.example",
            "auth": {
                "profile": "api_key",
                "inject": { "to": "header", "key": "X-API-Key" }
            },
            "request": {
                "method": "POST",
                "path": "/imgdef/compare",
                "body_encoding": "multipart",
                "wrap": "none",
                "multipart_parts": [
                    { "name": "filename", "source_field": "filename", "kind": "text", "required": true },
                    { "name": "threshold", "source_field": "threshold", "kind": "text", "required": true },
                    {
                        "name": "image",
                        "source_field": "image",
                        "kind": "file_base64",
                        "filename_field": "filename",
                        "default_filename": "portrait.jpg",
                        "content_type": "image/jpeg",
                        "required": true
                    }
                ]
            }
        })
    }

    #[test]
    fn non_multipart_roundtrip_omits_multipart_parts_field() {
        let legacy = serde_json::json!({
            "adapter": "http_json",
            "base_url": "https://up.example",
            "request": {
                "method": "POST",
                "path": "/v1/echo",
                "body_encoding": "json"
            }
        });
        let spec = parse_and_validate_egress(&legacy).unwrap();
        let serialized = serde_json::to_value(&spec).unwrap();
        assert!(serialized["request"].get("multipart_parts").is_none());
    }

    #[test]
    fn multipart_valid_egress_passes() {
        let v = sample_multipart_egress();
        let spec = parse_and_validate_egress(&v).unwrap();
        assert_eq!(spec.request.body_encoding, BodyEncoding::Multipart);
        assert_eq!(spec.request.body_encoding.as_str(), "multipart");
        assert_eq!(spec.request.multipart_parts.len(), 3);
    }

    #[test]
    fn multipart_rejects_invalid_combinations() {
        // Non-multipart with multipart_parts
        let mut v = serde_json::json!({
            "adapter": "http_json",
            "base_url": "https://up.example",
            "request": {
                "method": "POST",
                "path": "/x",
                "body_encoding": "json",
                "multipart_parts": [{ "name": "a", "source_field": "a", "kind": "text" }]
            }
        });
        assert!(parse_and_validate_egress(&v).is_err());

        // Non-http_json adapter
        v = sample_multipart_egress();
        v["adapter"] = serde_json::json!("http_envelope");
        assert!(parse_and_validate_egress(&v).is_err());

        // GET / DELETE method
        for bad_method in ["GET", "DELETE"] {
            v = sample_multipart_egress();
            v["request"]["method"] = serde_json::json!(bad_method);
            assert!(parse_and_validate_egress(&v).is_err(), "{bad_method}");
        }

        // wrap = method_biz_content
        v = sample_multipart_egress();
        v["request"]["wrap"] = serde_json::json!("method_biz_content");
        assert!(parse_and_validate_egress(&v).is_err());

        // empty multipart_parts
        v = sample_multipart_egress();
        v["request"]["multipart_parts"] = serde_json::json!([]);
        assert!(parse_and_validate_egress(&v).is_err());

        // > 32 multipart_parts
        v = sample_multipart_egress();
        let too_many: Vec<_> = (0..=MAX_MULTIPART_PARTS)
            .map(|i| serde_json::json!({ "name": format!("f{i}"), "source_field": format!("f{i}"), "kind": "text" }))
            .collect();
        v["request"]["multipart_parts"] = serde_json::Value::Array(too_many);
        assert!(parse_and_validate_egress(&v).is_err());

        // duplicate part.name
        v = sample_multipart_egress();
        v["request"]["multipart_parts"][1]["name"] = serde_json::json!("filename");
        assert!(parse_and_validate_egress(&v).is_err());

        // part.name with quote or newline
        for bad_name in ["a\"b", "a\nb", "a\\b", ""] {
            v = sample_multipart_egress();
            v["request"]["multipart_parts"][0]["name"] = serde_json::json!(bad_name);
            assert!(parse_and_validate_egress(&v).is_err(), "{bad_name:?}");
        }

        // text part with default_filename or content_type
        v = sample_multipart_egress();
        v["request"]["multipart_parts"][0]["default_filename"] = serde_json::json!("a.txt");
        assert!(parse_and_validate_egress(&v).is_err());

        v = sample_multipart_egress();
        v["request"]["multipart_parts"][0]["content_type"] = serde_json::json!("text/plain");
        assert!(parse_and_validate_egress(&v).is_err());

        // default_filename = ".."
        v = sample_multipart_egress();
        v["request"]["multipart_parts"][2]["default_filename"] = serde_json::json!("..");
        assert!(parse_and_validate_egress(&v).is_err());

        // request.content_type non-empty
        v = sample_multipart_egress();
        v["request"]["content_type"] = serde_json::json!("multipart/form-data");
        assert!(parse_and_validate_egress(&v).is_err());

        // static request.headers Content-Type
        v = sample_multipart_egress();
        v["request"]["headers"] = serde_json::json!({ "Content-Type": "multipart/form-data" });
        assert!(parse_and_validate_egress(&v).is_err());

        // spec.crypto non-empty
        v = sample_multipart_egress();
        v["crypto"] = serde_json::json!({
            "version": 1,
            "mode": "cipher",
            "crypt": "aes-256-gcm",
            "encodings": { "payload": "base64", "signature": "base64", "iv": "base64" },
            "iv": "random",
            "scope": "whole_body"
        });
        assert!(parse_and_validate_egress(&v).is_err());

        // auth profile SignForm / GrpcMetadata
        for bad_profile in [AUTH_SIGN_FORM, AUTH_GRPC_METADATA] {
            v = sample_multipart_egress();
            v["auth"] = serde_json::json!({ "profile": bad_profile });
            assert!(parse_and_validate_egress(&v).is_err(), "{bad_profile}");
        }

        // auth.inject.to = first_frame
        v = sample_multipart_egress();
        v["auth"] = serde_json::json!({
            "profile": "api_key",
            "inject": { "to": "first_frame", "key": "token" }
        });
        assert!(parse_and_validate_egress(&v).is_err());

        // auth.inject.key = Content-Type
        v = sample_multipart_egress();
        v["auth"] = serde_json::json!({
            "profile": "api_key",
            "inject": { "to": "header", "key": "Content-Type" }
        });
        assert!(parse_and_validate_egress(&v).is_err());
    }
}
