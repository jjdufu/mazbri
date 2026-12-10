use super::response::ProxyError;
use mazbri_core::crypto::transport::TransportEnvelope;
use serde::de::Deserializer;
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

pub(crate) const MAX_PATH_LENGTH: usize = 2048;
pub(crate) const MAX_QUERY_PARAMS: usize = 50;
pub(crate) const MAX_HEADERS: usize = 50;
pub(crate) const MAX_HEADER_KEY_LENGTH: usize = 256;
pub(crate) const MAX_HEADER_VALUE_LENGTH: usize = 4096;
pub(crate) const MAX_FINGERPRINT_LENGTH: usize = 256;
pub(crate) const MAX_BODY_SIZE: usize = 10 * 1024 * 1024;
const ALLOWED_METHODS: &[&str] = &["GET", "POST", "PUT", "DELETE", "PATCH", "HEAD", "OPTIONS"];

pub(crate) fn sanitize_input(input: &str) -> String {
    const MAX_LENGTH: usize = 100;
    let truncated = if input.len() > MAX_LENGTH {
        let mut end = MAX_LENGTH;
        while !input.is_char_boundary(end) && end > 0 {
            end -= 1;
        }
        &input[..end]
    } else {
        input
    };
    truncated
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect()
}

/// 网关请求业务载荷：反序列化时直接校验并捕获原始 JSON 文本切片，不构建 `serde_json::Value` 树。
#[derive(Debug, Clone)]
pub struct GatewayRequestBody(Arc<str>);

impl Serialize for GatewayRequestBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match serde_json::from_str::<&RawValue>(&self.0) {
            Ok(rv) => rv.serialize(serializer),
            Err(_) => self.0.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for GatewayRequestBody {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        Ok(Self(Arc::from(raw.get())))
    }
}

impl GatewayRequestBody {
    #[must_use]
    pub fn is_json_object(&self) -> bool {
        self.0.trim_start().starts_with('{')
    }

    #[must_use]
    pub fn as_raw_json_str(&self) -> &str {
        self.0.as_ref()
    }

    /// # Errors
    ///
    /// 请求体超过大小上限、为 `null` 或顶层为标量数值/布尔值时返回 `ProxyError::BadRequest`。
    pub fn validate(&self) -> Result<(), ProxyError> {
        let trimmed = self.0.trim_start();
        if trimmed.len() > MAX_BODY_SIZE {
            return Err(ProxyError::BadRequest(format!(
                "Body too large: max {MAX_BODY_SIZE} bytes"
            )));
        }
        match trimmed.as_bytes().first().copied() {
            Some(b'{' | b'[' | b'"') => Ok(()),
            Some(b'n') if trimmed.trim_end() == "null" => Err(ProxyError::BadRequest(
                "Request body must not be null".to_string(),
            )),
            _ => Err(ProxyError::BadRequest("Invalid JSON body type".to_string())),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayRequest {
    #[serde(with = "mazbri_core::serde_arc_str")]
    pub product_id: Arc<str>,
    pub path: String,
    #[serde(default = "default_method")]
    pub method: String,
    #[serde(default)]
    pub fingerprint: Option<String>,
    #[serde(default)]
    pub query: Option<HashMap<String, String>>,
    #[serde(default)]
    pub headers: Option<HashMap<String, String>>,
    #[serde(default)]
    pub body: Option<GatewayRequestBody>,
}

fn default_method() -> String {
    "POST".to_string()
}

impl GatewayRequest {
    /// 反序列化后立即归一化：去除 `method` 首尾空白并转大写，空白 `fingerprint` 归一为 `None`。
    pub fn normalize(&mut self) {
        self.method = self.method.trim().to_ascii_uppercase();
        if self
            .fingerprint
            .as_deref()
            .is_some_and(|fp| fp.trim().is_empty())
        {
            self.fingerprint = None;
        }
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn validate(&self) -> Result<(), ProxyError> {
        if self.product_id.is_empty() {
            return Err(ProxyError::BadRequest("product_id 不能为空".to_string()));
        }
        if self.product_id.len() > 64 {
            return Err(ProxyError::BadRequest(
                "product_id 长度超过限制: 最大 64 字节".to_string(),
            ));
        }
        if !self
            .product_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' || c == '/')
        {
            return Err(ProxyError::BadRequest(
                "product_id 包含非法字符，仅允许字母、数字、-、_、.、/".to_string(),
            ));
        }
        if !ALLOWED_METHODS.contains(&self.method.as_str()) {
            return Err(ProxyError::BadRequest(format!(
                "不支持的 HTTP method: {}",
                sanitize_input(&self.method)
            )));
        }
        if let Some(ref fp) = self.fingerprint {
            if fp.is_empty() || fp.len() > MAX_FINGERPRINT_LENGTH {
                return Err(ProxyError::BadRequest(format!(
                    "fingerprint 长度必须在 1..={MAX_FINGERPRINT_LENGTH} 字节之间"
                )));
            }
            if !fp.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
                return Err(ProxyError::BadRequest(
                    "fingerprint 仅允许可见 ASCII 字符 (0x21..=0x7E)".to_string(),
                ));
            }
        }
        validate_inner_path(&self.path)?;
        if let Some(ref query) = self.query {
            if query.len() > MAX_QUERY_PARAMS {
                return Err(ProxyError::BadRequest(format!(
                    "查询参数数量超过限制: 最大 {MAX_QUERY_PARAMS} 个"
                )));
            }
            for (key, value) in query {
                if key.len() > MAX_HEADER_KEY_LENGTH {
                    return Err(ProxyError::BadRequest(format!(
                        "查询参数 key 长度超过限制: 最大 {MAX_HEADER_KEY_LENGTH} 字节"
                    )));
                }
                if value.len() > MAX_HEADER_VALUE_LENGTH {
                    return Err(ProxyError::BadRequest(format!(
                        "查询参数 value 长度超过限制: 最大 {MAX_HEADER_VALUE_LENGTH} 字节"
                    )));
                }
                if contains_crlf_or_nul(key) || contains_crlf_or_nul(value) {
                    return Err(ProxyError::BadRequest(
                        "查询参数禁止包含回车、换行或空字符".to_string(),
                    ));
                }
            }
        }
        if let Some(ref headers) = self.headers {
            if headers.len() > MAX_HEADERS {
                return Err(ProxyError::BadRequest(format!(
                    "请求头数量超过限制: 最大 {MAX_HEADERS} 个"
                )));
            }
            for (key, value) in headers {
                if key.len() > MAX_HEADER_KEY_LENGTH {
                    return Err(ProxyError::BadRequest(format!(
                        "请求头 key 长度超过限制: 最大 {MAX_HEADER_KEY_LENGTH} 字节"
                    )));
                }
                if value.len() > MAX_HEADER_VALUE_LENGTH {
                    return Err(ProxyError::BadRequest(format!(
                        "请求头 value 长度超过限制: 最大 {MAX_HEADER_VALUE_LENGTH} 字节"
                    )));
                }
                if contains_crlf_or_nul(key) || contains_crlf_or_nul(value) {
                    return Err(ProxyError::BadRequest(
                        "请求头禁止包含回车、换行或空字符".to_string(),
                    ));
                }
            }
        }
        if let Some(ref body) = self.body {
            body.validate()?;
        }
        Ok(())
    }
}

fn contains_crlf_or_nul(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0'))
}

fn validate_inner_path(path: &str) -> Result<(), ProxyError> {
    if path.is_empty() || !path.starts_with('/') {
        return Err(ProxyError::BadRequest("路径必须以 '/' 开头".to_string()));
    }
    if path.len() > MAX_PATH_LENGTH {
        return Err(ProxyError::BadRequest(format!(
            "路径长度超过限制: 最大 {MAX_PATH_LENGTH} 字节"
        )));
    }
    if path
        .chars()
        .any(|c| c.is_control() || matches!(c, '?' | '#' | '\\'))
    {
        return Err(ProxyError::BadRequest(
            "路径包含非法字符（控制字符、?、# 或 \\）".to_string(),
        ));
    }
    let lower = path.to_ascii_lowercase();
    if lower.contains("%2f")
        || lower.contains("%5c")
        || lower.contains("%00")
        || lower.contains("%2e%2e")
    {
        return Err(ProxyError::BadRequest(
            "路径包含禁止的百分号编码序列".to_string(),
        ));
    }
    for segment in path.split('/') {
        if segment == ".." {
            return Err(ProxyError::BadRequest(
                "路径禁止包含 '..' 穿越段".to_string(),
            ));
        }
        let decoded = percent_decode_once(segment);
        if decoded == ".."
            || decoded
                .chars()
                .any(|c| c.is_control() || matches!(c, '/' | '\\'))
        {
            return Err(ProxyError::BadRequest(
                "路径解码后包含非法穿越段或控制字符".to_string(),
            ));
        }
    }
    Ok(())
}

fn percent_decode_once(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn update_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn hash_canonical_json_value(hasher: &mut Sha256, value: &serde_json::Value) {
    match value {
        serde_json::Value::Null => hasher.update([0x10_u8]),
        serde_json::Value::Bool(b) => hasher.update([0x11_u8, u8::from(*b)]),
        serde_json::Value::Number(n) => {
            hasher.update([0x12_u8]);
            update_len_prefixed(hasher, n.to_string().as_bytes());
        }
        serde_json::Value::String(s) => {
            hasher.update([0x13_u8]);
            update_len_prefixed(hasher, s.as_bytes());
        }
        serde_json::Value::Array(items) => {
            hasher.update([0x14_u8]);
            hasher.update((items.len() as u64).to_be_bytes());
            for item in items {
                hash_canonical_json_value(hasher, item);
            }
        }
        serde_json::Value::Object(map) => {
            hasher.update([0x15_u8]);
            let sorted: BTreeMap<&str, &serde_json::Value> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            hasher.update((sorted.len() as u64).to_be_bytes());
            for (k, v) in sorted {
                update_len_prefixed(hasher, k.as_bytes());
                hash_canonical_json_value(hasher, v);
            }
        }
    }
}

/// 统一规范化请求体摘要：无体写入 `0x00`；合法 JSON 写入 `0x01` + 键排序且带类型标记字节的递归摘要；
/// 非 JSON 写入 `0x02` + 长度前缀 + 原始字节（严禁退化为 `Value::Null`）。
pub(crate) fn update_canonical_request_body(
    hasher: &mut Sha256,
    body: Option<&GatewayRequestBody>,
) {
    let Some(body) = body else {
        hasher.update([0x00_u8]);
        return;
    };
    let raw = body.as_raw_json_str().trim();
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) {
        hasher.update([0x01_u8]);
        hash_canonical_json_value(hasher, &val);
    } else {
        hasher.update([0x02_u8]);
        update_len_prefixed(hasher, raw.as_bytes());
    }
}

/// 统一规范化请求 SHA-256 摘要，供幂等防重、响应缓存与熔断降级快照共享。
#[must_use]
pub(crate) fn canonical_request_sha256(
    req: &GatewayRequest,
    partition: Option<&str>,
    include_route_headers: bool,
) -> String {
    let mut hasher = Sha256::new();
    match partition {
        Some(part) => {
            hasher.update([0x01_u8]);
            update_len_prefixed(&mut hasher, part.as_bytes());
        }
        None => hasher.update([0x00_u8]),
    }
    update_len_prefixed(&mut hasher, req.product_id.as_bytes());
    let upper_method = req.method.trim().to_ascii_uppercase();
    update_len_prefixed(&mut hasher, upper_method.as_bytes());
    update_len_prefixed(&mut hasher, req.path.as_bytes());

    if include_route_headers {
        let mut route_headers: BTreeMap<String, &str> = BTreeMap::new();
        if let Some(ref headers) = req.headers {
            for (k, v) in headers {
                let lower = k.trim().to_ascii_lowercase();
                if matches!(lower.as_str(), "x-api-version" | "accept" | "content-type") {
                    route_headers.insert(lower, v.trim());
                }
            }
        }
        hasher.update((route_headers.len() as u64).to_be_bytes());
        for (k, v) in route_headers {
            update_len_prefixed(&mut hasher, k.as_bytes());
            update_len_prefixed(&mut hasher, v.as_bytes());
        }
    }

    if let Some(ref query) = req.query {
        let sorted: BTreeMap<&str, &str> = query
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        hasher.update((sorted.len() as u64).to_be_bytes());
        for (k, v) in sorted {
            update_len_prefixed(&mut hasher, k.as_bytes());
            update_len_prefixed(&mut hasher, v.as_bytes());
        }
    } else {
        hasher.update(0_u64.to_be_bytes());
    }

    update_canonical_request_body(&mut hasher, req.body.as_ref());
    hex::encode(hasher.finalize())
}

#[derive(Debug, Clone)]
pub enum GatewayRequestPayload {
    Plain(GatewayRequest),
    Encrypted(TransportEnvelope),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_body_accepts_object_array_string_and_rejects_scalars() {
        let req_obj: GatewayRequest = serde_json::from_str(
            r#"{"product_id":"p1","path":"/v1","body":{"k":1,"nested":[true]}}"#,
        )
        .unwrap();
        assert!(req_obj.validate().is_ok());
        assert!(req_obj.body.as_ref().unwrap().is_json_object());
        assert_eq!(
            req_obj.body.as_ref().unwrap().as_raw_json_str(),
            r#"{"k":1,"nested":[true]}"#
        );

        let req_arr: GatewayRequest =
            serde_json::from_str(r#"{"product_id":"p1","path":"/v1","body":[1,2]}"#).unwrap();
        assert!(req_arr.validate().is_ok());
        assert!(!req_arr.body.as_ref().unwrap().is_json_object());

        let req_str: GatewayRequest =
            serde_json::from_str(r#"{"product_id":"p1","path":"/v1","body":"hello"}"#).unwrap();
        assert!(req_str.validate().is_ok());

        let req_num: GatewayRequest =
            serde_json::from_str(r#"{"product_id":"p1","path":"/v1","body":42}"#).unwrap();
        assert!(req_num.validate().is_err());

        let null_body: GatewayRequestBody = serde_json::from_str("null").unwrap();
        assert!(
            null_body
                .validate()
                .unwrap_err()
                .to_string()
                .contains("must not be null")
        );
    }

    #[test]
    fn normalize_and_validate_enforces_method_fingerprint_path_and_headers() {
        let mut req: GatewayRequest = serde_json::from_str(
            r#"{"product_id":"p1","path":"/v1/files/report..v2","method":" post ","fingerprint":"   "}"#,
        )
        .unwrap();
        req.normalize();
        assert_eq!(req.method, "POST");
        assert_eq!(req.fingerprint, None);
        assert!(req.validate().is_ok());

        for bad_path in [
            "relative/path",
            "/v1/../secret",
            "/v1/%2e%2e/secret",
            "/v1/.%2e/secret",
            "/v1/%2fsecret",
            "/v1/%5csecret",
            "/v1/a%00b",
            "/v1/path?q=1",
            "/v1/path#frag",
            "/v1/a\\b",
        ] {
            let mut r = req.clone();
            r.path = bad_path.to_string();
            assert!(r.validate().is_err(), "path must be rejected: {bad_path}");
        }

        let mut bad_method = req.clone();
        bad_method.method = "TRACE".to_string();
        assert!(bad_method.validate().is_err());

        let mut bad_fp = req.clone();
        bad_fp.fingerprint = Some("fp with space".to_string());
        assert!(bad_fp.validate().is_err());
        bad_fp.fingerprint = Some("x".repeat(257));
        assert!(bad_fp.validate().is_err());

        let mut bad_hdr = req.clone();
        bad_hdr.headers = Some(HashMap::from([("x-test".into(), "ok\r\nevil".into())]));
        assert!(bad_hdr.validate().is_err());

        let mut bad_query = req;
        bad_query.query = Some(HashMap::from([("k".into(), "v\0".into())]));
        assert!(bad_query.validate().is_err());
    }

    #[test]
    fn canonical_body_digest_distinguishes_types_and_non_json_bytes() {
        let mut h_str = Sha256::new();
        update_canonical_request_body(
            &mut h_str,
            Some(&GatewayRequestBody(Arc::from(r#"{"a":"1"}"#))),
        );
        let mut h_num = Sha256::new();
        update_canonical_request_body(
            &mut h_num,
            Some(&GatewayRequestBody(Arc::from(r#"{"a":1}"#))),
        );
        assert_ne!(h_str.finalize(), h_num.finalize());

        let mut h_raw1 = Sha256::new();
        update_canonical_request_body(
            &mut h_raw1,
            Some(&GatewayRequestBody(Arc::from("<xml>a</xml>"))),
        );
        let mut h_raw2 = Sha256::new();
        update_canonical_request_body(
            &mut h_raw2,
            Some(&GatewayRequestBody(Arc::from("<xml>b</xml>"))),
        );
        let mut h_null = Sha256::new();
        update_canonical_request_body(&mut h_null, Some(&GatewayRequestBody(Arc::from("null"))));
        let d1 = h_raw1.finalize();
        let d2 = h_raw2.finalize();
        let dn = h_null.finalize();
        assert_ne!(d1, d2);
        assert_ne!(d1, dn);
    }
}
