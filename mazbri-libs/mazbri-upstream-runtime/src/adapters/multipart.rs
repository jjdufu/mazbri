//! RFC 7578 `multipart/form-data` 二进制帧构建器、预检与预览同源内核。

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use mazbri_core::{
    ChannelEgressSpec, MAX_MULTIPART_PARTS, MultipartPartKind, MultipartPartSpec,
    json_path::extract_by_path, normalize_object_field_path,
};
use rand::Rng as _;
use serde::Serialize;
use serde_json::Value;
use std::borrow::Cow;
use std::sync::Arc;

use crate::types::{BizError, ExecuteError};

/// 单请求所有文件分片解码后的总二进制字节上限（1 MiB）。
pub const MAX_MULTIPART_DECODED_BYTES: usize = 1024 * 1024;
/// 客户端入参或 Base64 格式错误码（映射为 HTTP 400）。
pub const ERR_INVALID_MULTIPART_PAYLOAD: &str = "INVALID_MULTIPART_PAYLOAD";
/// 文件解码体积超出 1 MiB 上限错误码（映射为 HTTP 413）。
pub const ERR_PAYLOAD_TOO_LARGE: &str = "PAYLOAD_TOO_LARGE";

/// 客户端载荷问题（不发外部网络请求、不计入通道熔断器）。
#[derive(Debug, Clone)]
pub struct MultipartClientError {
    pub code: &'static str,
    pub message: String,
}

impl MultipartClientError {
    #[must_use]
    pub fn into_biz_error(self) -> BizError {
        BizError {
            code: self.code.to_string(),
            message: self.message,
            details: None,
        }
    }
}

/// 供 `transform_preview` 返回的单分片结构化摘要（不泄露原始二进制或超长 Base64）。
#[derive(Debug, Clone, Serialize)]
pub struct MultipartPartPreview {
    pub name: String,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    pub size_bytes: usize,
}

/// 组装完成的 RFC 7578 载荷与预览摘要。
pub struct AssembledMultipart {
    pub body: Arc<[u8]>,
    pub content_type: String,
    pub parts_preview: Vec<MultipartPartPreview>,
}

enum PreparedPart {
    Text {
        name: String,
        bytes: Vec<u8>,
    },
    File {
        name: String,
        filename: String,
        content_type: String,
        bytes: Vec<u8>,
    },
}

impl PreparedPart {
    fn payload_bytes(&self) -> &[u8] {
        match self {
            Self::Text { bytes, .. } | Self::File { bytes, .. } => bytes,
        }
    }

    fn preview(&self) -> MultipartPartPreview {
        match self {
            Self::Text { name, bytes } => MultipartPartPreview {
                name: name.clone(),
                kind: "text",
                filename: None,
                content_type: None,
                size_bytes: bytes.len(),
            },
            Self::File {
                name,
                filename,
                content_type,
                bytes,
            } => MultipartPartPreview {
                name: name.clone(),
                kind: "file_base64",
                filename: Some(filename.clone()),
                content_type: Some(content_type.clone()),
                size_bytes: bytes.len(),
            },
        }
    }
}

/// 组装 `multipart/form-data` 二进制帧。
///
/// - `Err(ExecuteError)`：通道 `spec` 契约本身非法（防御 `spec_validated == true` 直调场景）；
/// - `Ok(Err(MultipartClientError))`：调用方 JSON 载荷缺失必填项、Base64 非法或超出 1 MiB 上限；
/// - `Ok(Ok(AssembledMultipart))`：合法 RFC 7578 字节帧与预览摘要。
pub fn assemble_multipart(
    spec: &ChannelEgressSpec,
    payload: &Value,
) -> Result<Result<AssembledMultipart, MultipartClientError>, ExecuteError> {
    validate_runtime_spec(spec)?;
    if !payload.is_object() {
        return Ok(Err(invalid_payload(
            "multipart payload must be a JSON object",
        )));
    }

    let mut prepared = Vec::with_capacity(spec.request.multipart_parts.len());
    let mut total_file_bytes: usize = 0;
    let mut total_text_bytes: usize = 0;

    for part in &spec.request.multipart_parts {
        let norm_path = normalize_object_field_path(&part.source_field).map_err(|e| {
            ExecuteError::SpecInvalid(format!(
                "invalid multipart source_field '{}': {e}",
                part.source_field
            ))
        })?;
        let extracted = extract_by_path(payload, &norm_path);
        match part.kind {
            MultipartPartKind::Text => {
                if part.filename_field.is_some()
                    || part.default_filename.is_some()
                    || part.content_type.is_some()
                {
                    return Err(ExecuteError::SpecInvalid(format!(
                        "multipart text part '{}' must not set filename or content_type",
                        part.name
                    )));
                }
                match prepare_text_part(part, extracted, &mut total_text_bytes) {
                    Ok(Some(item)) => prepared.push(item),
                    Ok(None) => {}
                    Err(client_err) => return Ok(Err(client_err)),
                }
            }
            MultipartPartKind::FileBase64 => {
                match prepare_file_part(part, extracted, payload, &mut total_file_bytes)? {
                    Ok(Some(item)) => prepared.push(item),
                    Ok(None) => {}
                    Err(client_err) => return Ok(Err(client_err)),
                }
            }
        }
    }

    if prepared.is_empty() {
        return Ok(Err(invalid_payload("multipart body has no active parts")));
    }

    let boundary = choose_non_colliding_boundary(&prepared);
    let body = write_multipart_wire(&boundary, &prepared);
    let parts_preview = prepared.iter().map(PreparedPart::preview).collect();
    let content_type = format!("multipart/form-data; boundary={boundary}");

    Ok(Ok(AssembledMultipart {
        body: Arc::from(body),
        content_type,
        parts_preview,
    }))
}

fn validate_runtime_spec(spec: &ChannelEgressSpec) -> Result<(), ExecuteError> {
    if spec.crypto.is_some() {
        return Err(ExecuteError::SpecInvalid(
            "multipart body_encoding does not support egress.crypto".into(),
        ));
    }
    let method = spec.request.method.trim().to_ascii_uppercase();
    if !matches!(method.as_str(), "POST" | "PUT" | "PATCH") {
        return Err(ExecuteError::SpecInvalid(format!(
            "multipart body_encoding only supports POST/PUT/PATCH, got '{}'",
            spec.request.method
        )));
    }
    let len = spec.request.multipart_parts.len();
    if len == 0 || len > MAX_MULTIPART_PARTS {
        return Err(ExecuteError::SpecInvalid(format!(
            "multipart_parts count must be in 1..={MAX_MULTIPART_PARTS}"
        )));
    }
    Ok(())
}

fn invalid_payload(message: impl Into<String>) -> MultipartClientError {
    MultipartClientError {
        code: ERR_INVALID_MULTIPART_PAYLOAD,
        message: message.into(),
    }
}

fn payload_too_large(message: impl Into<String>) -> MultipartClientError {
    MultipartClientError {
        code: ERR_PAYLOAD_TOO_LARGE,
        message: message.into(),
    }
}

fn prepare_text_part(
    part: &MultipartPartSpec,
    extracted: Option<Value>,
    total_text_bytes: &mut usize,
) -> Result<Option<PreparedPart>, MultipartClientError> {
    let bytes = match extracted {
        None | Some(Value::Null) => {
            if part.required {
                return Err(invalid_payload(format!(
                    "missing required multipart text part '{}'",
                    part.name
                )));
            }
            return Ok(None);
        }
        Some(Value::String(s)) => {
            if !part.required && s.is_empty() {
                return Ok(None);
            }
            s.into_bytes()
        }
        Some(Value::Number(n)) => n.to_string().into_bytes(),
        Some(Value::Bool(b)) => b.to_string().into_bytes(),
        Some(Value::Array(_) | Value::Object(_)) => {
            return Err(invalid_payload(format!(
                "multipart text part '{}' source field must be scalar",
                part.name
            )));
        }
    };
    *total_text_bytes = total_text_bytes.saturating_add(bytes.len());
    if *total_text_bytes > MAX_MULTIPART_DECODED_BYTES {
        return Err(payload_too_large(format!(
            "multipart text part '{}' exceeds 1 MiB limit",
            part.name
        )));
    }
    Ok(Some(PreparedPart::Text {
        name: part.name.clone(),
        bytes,
    }))
}

fn prepare_file_part(
    part: &MultipartPartSpec,
    extracted: Option<Value>,
    payload: &Value,
    total_file_bytes: &mut usize,
) -> Result<Result<Option<PreparedPart>, MultipartClientError>, ExecuteError> {
    let raw = match extracted {
        None | Some(Value::Null) => {
            return Ok(if part.required {
                Err(invalid_payload(format!(
                    "missing required multipart file part '{}'",
                    part.name
                )))
            } else {
                Ok(None)
            });
        }
        Some(Value::String(s)) => s,
        Some(_) => {
            return Ok(Err(invalid_payload(format!(
                "multipart file part '{}' source field must be a base64 string",
                part.name
            ))));
        }
    };

    let raw_trimmed = raw.trim();
    if raw_trimmed.is_empty() {
        return Ok(if part.required {
            Err(invalid_payload(format!(
                "missing required multipart file part '{}'",
                part.name
            )))
        } else {
            Ok(None)
        });
    }

    let (data_uri_mime, b64_body) = match parse_data_uri(raw_trimmed, &part.name) {
        Ok(pair) => pair,
        Err(client_err) => return Ok(Err(client_err)),
    };

    let decoded = match decode_base64_bounded(b64_body, &part.name, total_file_bytes) {
        Ok(bytes) => bytes,
        Err(client_err) => return Ok(Err(client_err)),
    };

    let filename = resolve_filename(part, payload)?;
    let content_type = resolve_mime(part, data_uri_mime, &decoded);

    Ok(Ok(Some(PreparedPart::File {
        name: part.name.clone(),
        filename,
        content_type,
        bytes: decoded,
    })))
}

fn parse_data_uri<'a>(
    raw_trimmed: &'a str,
    part_name: &str,
) -> Result<(Option<&'a str>, &'a str), MultipartClientError> {
    let is_data_uri = raw_trimmed
        .as_bytes()
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"data:"));
    if !is_data_uri {
        return Ok((None, raw_trimmed));
    }
    let Some((header, b64_body)) = raw_trimmed.split_once(',') else {
        return Err(invalid_payload(format!(
            "multipart file part '{part_name}' has malformed data URI"
        )));
    };
    let header_trimmed = header.trim_end();
    let ends_with_base64 = header_trimmed
        .len()
        .checked_sub(7)
        .and_then(|start| header_trimmed.as_bytes().get(start..))
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b";base64"));
    if !ends_with_base64 {
        return Err(invalid_payload(format!(
            "multipart file part '{part_name}' data URI must use ;base64 encoding"
        )));
    }
    let meta = &header[5..];
    let candidate = meta.split(';').next().unwrap_or("").trim();
    let valid_mime = (!candidate.is_empty()
        && candidate.contains('/')
        && !candidate.starts_with('/')
        && !candidate.ends_with('/')
        && !candidate
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | ';' | '\r' | '\n')))
    .then_some(candidate);
    Ok((valid_mime, b64_body))
}

fn decode_base64_bounded(
    b64_body: &str,
    part_name: &str,
    total_file_bytes: &mut usize,
) -> Result<Vec<u8>, MultipartClientError> {
    let has_ws = b64_body
        .bytes()
        .any(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'));
    let clean: Cow<'_, [u8]> = if has_ws {
        Cow::Owned(
            b64_body
                .bytes()
                .filter(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
                .collect(),
        )
    } else {
        Cow::Borrowed(b64_body.as_bytes())
    };
    if clean.is_empty() {
        return Ok(Vec::new());
    }

    let pad = clean
        .iter()
        .rev()
        .take(2)
        .take_while(|&&b| b == b'=')
        .count();
    let unpadded_len = clean.len() - pad;
    if unpadded_len % 4 == 1 {
        return Err(invalid_payload(format!(
            "multipart file part '{part_name}' has invalid base64 length"
        )));
    }
    let estimated_bytes = (unpadded_len * 3) / 4;
    if estimated_bytes > MAX_MULTIPART_DECODED_BYTES
        || total_file_bytes.saturating_add(estimated_bytes) > MAX_MULTIPART_DECODED_BYTES
    {
        return Err(payload_too_large(format!(
            "multipart file part '{part_name}' exceeds 1 MiB limit"
        )));
    }

    let decoded = if clean.len().is_multiple_of(4) {
        STANDARD.decode(clean.as_ref())
    } else if pad == 0 {
        STANDARD_NO_PAD.decode(clean.as_ref())
    } else {
        return Err(invalid_payload(format!(
            "multipart file part '{part_name}' has invalid base64 padding"
        )));
    }
    .map_err(|_| {
        invalid_payload(format!(
            "multipart file part '{part_name}' contains invalid base64"
        ))
    })?;

    *total_file_bytes = total_file_bytes.saturating_add(decoded.len());
    if *total_file_bytes > MAX_MULTIPART_DECODED_BYTES {
        return Err(payload_too_large(format!(
            "multipart file part '{part_name}' exceeds 1 MiB limit"
        )));
    }
    Ok(decoded)
}

fn sanitize_filename(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !c.is_control() && !matches!(c, '/' | '\\' | '"' | '\r' | '\n'))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn resolve_filename(part: &MultipartPartSpec, payload: &Value) -> Result<String, ExecuteError> {
    if let Some(ref field) = part.filename_field {
        let norm = normalize_object_field_path(field).map_err(|e| {
            ExecuteError::SpecInvalid(format!("invalid multipart filename_field '{field}': {e}"))
        })?;
        if let Some(Value::String(raw_name)) = extract_by_path(payload, &norm)
            && let Some(clean) = sanitize_filename(&raw_name)
        {
            return Ok(clean);
        }
    }
    if let Some(ref default_name) = part.default_filename
        && let Some(clean) = sanitize_filename(default_name)
    {
        return Ok(clean);
    }
    Ok("file.bin".to_string())
}

fn resolve_mime(part: &MultipartPartSpec, data_uri_mime: Option<&str>, decoded: &[u8]) -> String {
    if let Some(ct) = part
        .content_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return ct.to_string();
    }
    if let Some(uri_mime) = data_uri_mime {
        return uri_mime.to_string();
    }
    sniff_mime(decoded).to_string()
}

fn sniff_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A])
        || bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47])
    {
        "image/png"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.starts_with(b"%PDF") {
        "application/pdf"
    } else {
        "application/octet-stream"
    }
}

fn generate_boundary() -> String {
    let mut raw = [0u8; 16];
    rand::rng().fill_bytes(&mut raw);
    format!("----mazbri-mp-{}", hex::encode(raw))
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn choose_non_colliding_boundary(parts: &[PreparedPart]) -> String {
    for _ in 0..4 {
        let candidate = generate_boundary();
        let needle = candidate.as_bytes();
        if !parts
            .iter()
            .any(|p| contains_subslice(p.payload_bytes(), needle))
        {
            return candidate;
        }
    }
    generate_boundary()
}

fn write_multipart_wire(boundary: &str, parts: &[PreparedPart]) -> Vec<u8> {
    let est_payload: usize = parts.iter().map(|p| p.payload_bytes().len() + 160).sum();
    let mut buf = Vec::with_capacity(est_payload + boundary.len() + 16);
    for part in parts {
        buf.extend_from_slice(b"--");
        buf.extend_from_slice(boundary.as_bytes());
        buf.extend_from_slice(b"\r\n");
        match part {
            PreparedPart::Text { name, bytes } => {
                buf.extend_from_slice(b"Content-Disposition: form-data; name=\"");
                buf.extend_from_slice(name.as_bytes());
                buf.extend_from_slice(b"\"\r\n\r\n");
                buf.extend_from_slice(bytes);
                buf.extend_from_slice(b"\r\n");
            }
            PreparedPart::File {
                name,
                filename,
                content_type,
                bytes,
            } => {
                buf.extend_from_slice(b"Content-Disposition: form-data; name=\"");
                buf.extend_from_slice(name.as_bytes());
                buf.extend_from_slice(b"\"; filename=\"");
                buf.extend_from_slice(filename.as_bytes());
                buf.extend_from_slice(b"\"\r\nContent-Type: ");
                buf.extend_from_slice(content_type.as_bytes());
                buf.extend_from_slice(b"\r\n\r\n");
                buf.extend_from_slice(bytes);
                buf.extend_from_slice(b"\r\n");
            }
        }
    }
    buf.extend_from_slice(b"--");
    buf.extend_from_slice(boundary.as_bytes());
    buf.extend_from_slice(b"--\r\n");
    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::RuntimeEngine;
    use crate::types::{ExecuteMode, ExecuteOptions, InvokeInput, can_passthrough_request_json};
    use mazbri_core::net::ssrf::SsrfChecker;
    use mazbri_core::{
        ADAPTER_HTTP_JSON, AUTH_AWS_SIGV4, AUTH_DIGEST, AUTH_GETTOKEN, AUTH_HAWK, AuthAwsSpec,
        AuthDigestSpec, AuthHawkSpec, AuthInjectSpec, AuthInvalidationSpec, AuthSpec, BodyEncoding,
        EgressRequestSpec,
    };
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn text_part(name: &str, source_field: &str, required: bool) -> MultipartPartSpec {
        MultipartPartSpec {
            name: name.into(),
            source_field: source_field.into(),
            kind: MultipartPartKind::Text,
            filename_field: None,
            default_filename: None,
            content_type: None,
            required,
        }
    }

    fn file_part(
        name: &str,
        source_field: &str,
        filename_field: Option<&str>,
        default_filename: Option<&str>,
        content_type: Option<&str>,
        required: bool,
    ) -> MultipartPartSpec {
        MultipartPartSpec {
            name: name.into(),
            source_field: source_field.into(),
            kind: MultipartPartKind::FileBase64,
            filename_field: filename_field.map(str::to_string),
            default_filename: default_filename.map(str::to_string),
            content_type: content_type.map(str::to_string),
            required,
        }
    }

    fn multipart_spec(base_url: &str, parts: Vec<MultipartPartSpec>) -> ChannelEgressSpec {
        ChannelEgressSpec {
            adapter: ADAPTER_HTTP_JSON.into(),
            base_url: base_url.into(),
            request: EgressRequestSpec {
                method: "POST".into(),
                path: "/upload".into(),
                body_encoding: BodyEncoding::Multipart,
                multipart_parts: parts,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn test_engine() -> RuntimeEngine {
        let ssrf = SsrfChecker::with_allow_private_and_loopback(true, true);
        let client = Arc::new(reqwest::Client::builder().no_proxy().build().unwrap());
        RuntimeEngine::new(client, ssrf)
    }

    fn make_input(
        spec: ChannelEgressSpec,
        payload: Value,
        mode: ExecuteMode,
        credentials: HashMap<String, String>,
    ) -> InvokeInput {
        InvokeInput {
            supplier_id: "sup-1".into(),
            supplier_code: "SUP".into(),
            channel_id: "ch-1".into(),
            request_id: "req-mp-1".into(),
            payload,
            raw_payload_json: None,
            spec: Arc::new(spec),
            spec_validated: true,
            config: None,
            timeout: Duration::from_secs(5),
            mode,
            options: ExecuteOptions::default(),
            credentials,
            pipeline_keys: None,
            artifact_bytes: None,
            descriptor_pool: None,
            cache_key: None,
        }
    }

    async fn read_full_http_request(sock: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
        let mut raw = Vec::new();
        let mut chunk = [0u8; 8192];
        let header_end = loop {
            let n = sock.read(&mut chunk).await.unwrap();
            assert!(n > 0, "unexpected EOF before HTTP headers complete");
            raw.extend_from_slice(&chunk[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
        };
        let header_str = String::from_utf8_lossy(&raw[..header_end]).into_owned();
        let content_len = header_str
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let body_start = header_end + 4;
        while raw.len() < body_start + content_len {
            let n = sock.read(&mut chunk).await.unwrap();
            assert!(n > 0, "unexpected EOF while reading HTTP body");
            raw.extend_from_slice(&chunk[..n]);
        }
        (
            header_str,
            raw[body_start..body_start + content_len].to_vec(),
        )
    }

    fn find_header_ci(headers: &str, name: &str) -> Option<String> {
        headers.lines().find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_string())
        })
    }

    #[test]
    fn can_passthrough_is_false_for_multipart() {
        let spec = multipart_spec("http://127.0.0.1", vec![text_part("a", "a", true)]);
        assert!(!can_passthrough_request_json(
            &spec,
            ExecuteMode::Production,
            &ExecuteOptions::default()
        ));
    }

    #[test]
    fn rfc7578_framing_data_uri_magic_sniff_and_filename_sanitization() {
        let jpeg_bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        let png_bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x01];
        let gif_bytes = b"GIF89a1234".to_vec();
        let webp_bytes = b"RIFF\x00\x00\x00\x00WEBP1234".to_vec();
        let pdf_bytes = b"%PDF-1.7\n".to_vec();
        let bin_bytes = vec![0x01, 0x02, 0x03, 0x04];

        assert_eq!(sniff_mime(&jpeg_bytes), "image/jpeg");
        assert_eq!(sniff_mime(&png_bytes), "image/png");
        assert_eq!(sniff_mime(&gif_bytes), "image/gif");
        assert_eq!(sniff_mime(&webp_bytes), "image/webp");
        assert_eq!(sniff_mime(&pdf_bytes), "application/pdf");
        assert_eq!(sniff_mime(&bin_bytes), "application/octet-stream");

        let spec = multipart_spec(
            "http://127.0.0.1",
            vec![
                text_part("threshold", "threshold", true),
                file_part(
                    "img_uri",
                    "uri_file",
                    Some("evil_name"),
                    Some("fallback.png"),
                    None,
                    true,
                ),
                file_part(
                    "img_dotdot",
                    "jpg_file",
                    Some("dotdot_name"),
                    Some("def.jpg"),
                    None,
                    true,
                ),
                file_part(
                    "img_slash",
                    "bin_file",
                    Some("slash_name"),
                    None,
                    None,
                    true,
                ),
            ],
        );
        let payload = serde_json::json!({
            "threshold": 10,
            "evil_name": "../../ \"evil\"\r\n.jpg",
            "dotdot_name": "..",
            "slash_name": "/",
            "uri_file": format!("data:image/png;charset=utf-8;BASE64,{}", STANDARD.encode(&bin_bytes)),
            "jpg_file": STANDARD.encode(&jpeg_bytes),
            "bin_file": STANDARD.encode(&bin_bytes),
        });
        let assembled = assemble_multipart(&spec, &payload).unwrap().unwrap();
        let boundary = assembled
            .content_type
            .strip_prefix("multipart/form-data; boundary=")
            .expect("boundary header");
        assert!(boundary.starts_with("----mazbri-mp-"));

        let wire = String::from_utf8_lossy(&assembled.body);
        assert!(wire.starts_with(&format!("--{boundary}\r\n")));
        assert!(wire.ends_with(&format!("--{boundary}--\r\n")));
        assert!(wire.contains("Content-Disposition: form-data; name=\"threshold\"\r\n\r\n10\r\n"));
        assert!(wire.contains(
            "Content-Disposition: form-data; name=\"img_uri\"; filename=\".... evil.jpg\"\r\nContent-Type: image/png\r\n\r\n"
        ));
        assert!(wire.contains(
            "Content-Disposition: form-data; name=\"img_dotdot\"; filename=\"def.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n"
        ));
        assert!(wire.contains(
            "Content-Disposition: form-data; name=\"img_slash\"; filename=\"file.bin\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        ));
        assert_eq!(assembled.parts_preview.len(), 4);
    }

    #[tokio::test]
    async fn exact_1mib_succeeds_and_over_1mib_short_circuits_without_network() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let (_hdrs, body) = read_full_http_request(&mut sock).await;
                let resp_body = format!(r#"{{"received_bytes":{}}}"#, body.len());
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let engine = test_engine();
        let exact_bytes = vec![0xABu8; MAX_MULTIPART_DECODED_BYTES];
        let exact_b64 = STANDARD.encode(&exact_bytes);
        assert_eq!(exact_b64.len(), 1_398_104);
        assert!(exact_b64.ends_with("=="));

        let spec = multipart_spec(
            &format!("http://{addr}"),
            vec![
                text_part("filename", "filename", true),
                file_part("image", "image", Some("filename"), None, None, true),
            ],
        );
        let ok_res = engine
            .invoke(make_input(
                spec.clone(),
                serde_json::json!({ "filename": "1mib.bin", "image": exact_b64 }),
                ExecuteMode::Business,
                HashMap::new(),
            ))
            .await;
        assert!(ok_res.ok, "{:?}", ok_res.biz_error);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // 1 MiB + 1 byte -> PAYLOAD_TOO_LARGE, zero network hits
        let over_b64 = STANDARD.encode(vec![0xCDu8; MAX_MULTIPART_DECODED_BYTES + 1]);
        let over_res = engine
            .invoke(make_input(
                spec,
                serde_json::json!({ "filename": "too_big.bin", "image": over_b64 }),
                ExecuteMode::Business,
                HashMap::new(),
            ))
            .await;
        assert!(!over_res.ok);
        let biz = over_res.biz_error.expect("biz_error");
        assert_eq!(biz.code, ERR_PAYLOAD_TOO_LARGE);
        assert!(biz.details.is_none());
        assert_eq!(over_res.upstream_meta.expect("meta").status, 0);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Two parts 600 KiB + 500 KiB -> PAYLOAD_TOO_LARGE, zero network hits
        let dual_spec = multipart_spec(
            &format!("http://{addr}"),
            vec![
                file_part("a", "a", None, Some("a.bin"), None, true),
                file_part("b", "b", None, Some("b.bin"), None, true),
            ],
        );
        let dual_res = engine
            .invoke(make_input(
                dual_spec,
                serde_json::json!({
                    "a": STANDARD.encode(vec![1u8; 600 * 1024]),
                    "b": STANDARD.encode(vec![2u8; 500 * 1024]),
                }),
                ExecuteMode::Business,
                HashMap::new(),
            ))
            .await;
        assert!(!dual_res.ok);
        assert_eq!(dual_res.biz_error.expect("biz").code, ERR_PAYLOAD_TOO_LARGE);
        assert_eq!(dual_res.upstream_meta.expect("meta").status, 0);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn invalid_payload_does_not_trigger_auth_refresh_retry() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let token_hits = Arc::new(AtomicUsize::new(0));
        let token_hits_srv = Arc::clone(&token_hits);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let (hdrs, _) = read_full_http_request(&mut sock).await;
                if hdrs.contains(" /token ") {
                    token_hits_srv.fetch_add(1, Ordering::SeqCst);
                    let body = r#"{"access_token":"tok-1","expires_in":300}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let mut spec = multipart_spec(
            &format!("http://{addr}"),
            vec![file_part("image", "image", None, Some("a.png"), None, true)],
        );
        spec.auth = Some(AuthSpec {
            profile: AUTH_GETTOKEN.into(),
            token_url: Some(format!("http://{addr}/token")),
            token_jsonpath: Some("$.access_token".into()),
            inject: Some(AuthInjectSpec {
                to: "header".into(),
                key: "Authorization".into(),
                format: "Bearer {}".into(),
            }),
            invalidation: Some(AuthInvalidationSpec {
                http_status: vec![401],
                ..Default::default()
            }),
            ..Default::default()
        });

        let engine = test_engine();
        let res = engine
            .invoke(make_input(
                spec,
                serde_json::json!({ "image": "!!!not-base64!!!" }),
                ExecuteMode::Business,
                HashMap::new(),
            ))
            .await;
        assert!(!res.ok);
        assert_eq!(
            res.biz_error.expect("biz").code,
            ERR_INVALID_MULTIPART_PAYLOAD
        );
        assert_eq!(res.internal_retries, 0);
        assert_eq!(token_hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn digest_401_replays_identical_boundary_and_binary_bytes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<((String, Vec<u8>), (String, Vec<u8>))>();
        tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.unwrap();
            let (h1, b1) = read_full_http_request(&mut s1).await;
            let ct1 = find_header_ci(&h1, "content-type").unwrap_or_default();
            let resp1 = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"r\", nonce=\"n1\", qop=\"auth\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = s1.write_all(resp1.as_bytes()).await;

            let (mut s2, _) = listener.accept().await.unwrap();
            let (h2, b2) = read_full_http_request(&mut s2).await;
            let ct2 = find_header_ci(&h2, "content-type").unwrap_or_default();
            assert!(
                find_header_ci(&h2, "authorization")
                    .unwrap_or_default()
                    .starts_with("Digest ")
            );
            let body = r#"{"ok":true}"#;
            let resp2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s2.write_all(resp2.as_bytes()).await;
            let _ = tx.send(((ct1, b1), (ct2, b2)));
        });

        let mut spec = multipart_spec(
            &format!("http://{addr}"),
            vec![file_part("image", "image", None, Some("a.bin"), None, true)],
        );
        spec.auth = Some(AuthSpec {
            profile: AUTH_DIGEST.into(),
            digest: Some(AuthDigestSpec {
                realm: None,
                algorithm: "SHA-256".into(),
            }),
            ..Default::default()
        });
        let creds = HashMap::from([
            ("username".into(), "alice".into()),
            ("password".into(), "secret".into()),
        ]);
        let raw_bin = vec![0x00, 0xFF, 0x89, 0x50, 0x4E, 0x47, 0xFE, 0xED];
        let engine = test_engine();
        let res = engine
            .invoke(make_input(
                spec,
                serde_json::json!({ "image": STANDARD.encode(&raw_bin) }),
                ExecuteMode::Business,
                creds,
            ))
            .await;
        assert!(res.ok, "{:?}", res.error_message);
        let ((ct1, b1), (ct2, b2)) = rx.await.unwrap();
        assert_eq!(ct1, ct2);
        assert_eq!(b1, b2);
        assert!(contains_subslice(&b2, &raw_bin));
    }

    #[tokio::test]
    async fn engine_401_refreshes_token_and_resends_valid_multipart() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let token_seq = Arc::new(AtomicUsize::new(0));
        let token_seq_srv = Arc::clone(&token_seq);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let (hdrs, body) = read_full_http_request(&mut sock).await;
                if hdrs.contains(" /token ") {
                    let n = token_seq_srv.fetch_add(1, Ordering::SeqCst) + 1;
                    let resp_body = format!(r#"{{"access_token":"tok-{n}","expires_in":300}}"#);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let auth = find_header_ci(&hdrs, "authorization").unwrap_or_default();
                    let ct = find_header_ci(&hdrs, "content-type").unwrap_or_default();
                    assert!(ct.starts_with("multipart/form-data; boundary=----mazbri-mp-"));
                    assert!(contains_subslice(&body, b"hello-img"));
                    if auth == "Bearer tok-1" {
                        let resp = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        assert_eq!(auth, "Bearer tok-2");
                        let resp_body = r#"{"matched":true}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                            resp_body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                }
            }
        });

        let mut spec = multipart_spec(
            &format!("http://{addr}"),
            vec![file_part("image", "image", None, Some("a.bin"), None, true)],
        );
        spec.auth = Some(AuthSpec {
            profile: AUTH_GETTOKEN.into(),
            token_url: Some(format!("http://{addr}/token")),
            token_jsonpath: Some("$.access_token".into()),
            inject: Some(AuthInjectSpec {
                to: "header".into(),
                key: "Authorization".into(),
                format: "Bearer {}".into(),
            }),
            ..Default::default()
        });
        let engine = test_engine();
        let res = engine
            .invoke(make_input(
                spec,
                serde_json::json!({ "image": STANDARD.encode(b"hello-img") }),
                ExecuteMode::Business,
                HashMap::new(),
            ))
            .await;
        assert!(res.ok, "{:?}", res.error_message);
        assert_eq!(res.internal_retries, 1);
        assert_eq!(token_seq.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn aws_sigv4_and_hawk_sign_raw_multipart_bytes() {
        // AWS SigV4
        let listener_aws = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_aws = listener_aws.local_addr().unwrap();
        let (tx_aws, rx_aws) = tokio::sync::oneshot::channel::<(String, Vec<u8>)>();
        tokio::spawn(async move {
            let (mut sock, _) = listener_aws.accept().await.unwrap();
            let (hdrs, body) = read_full_http_request(&mut sock).await;
            let got_hash = find_header_ci(&hdrs, "x-amz-content-sha256").unwrap_or_default();
            let resp_body = r#"{"ok":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = tx_aws.send((got_hash, body));
        });

        let raw_bin = vec![0xFF, 0xD8, 0xFF, 0x00, 0x80, 0xFE];
        let mut aws_spec = multipart_spec(
            &format!("http://{addr_aws}"),
            vec![file_part("image", "image", None, Some("a.jpg"), None, true)],
        );
        aws_spec.auth = Some(AuthSpec {
            profile: AUTH_AWS_SIGV4.into(),
            aws: Some(AuthAwsSpec {
                region: "us-east-1".into(),
                service: "s3".into(),
            }),
            ..Default::default()
        });
        let engine = test_engine();
        let res = engine
            .invoke(make_input(
                aws_spec,
                serde_json::json!({ "image": STANDARD.encode(&raw_bin) }),
                ExecuteMode::Business,
                HashMap::from([
                    ("access_key_id".into(), "AKIAEXAMPLE".into()),
                    ("secret_access_key".into(), "secret-key".into()),
                ]),
            ))
            .await;
        assert!(res.ok, "{:?}", res.error_message);
        let (got_amz_hash, aws_body) = rx_aws.await.unwrap();
        assert_eq!(got_amz_hash, hex::encode(Sha256::digest(&aws_body)));

        // Hawk
        let listener_hawk = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_hawk = listener_hawk.local_addr().unwrap();
        let (tx_hawk, rx_hawk) = tokio::sync::oneshot::channel::<(String, String, Vec<u8>)>();
        tokio::spawn(async move {
            let (mut sock, _) = listener_hawk.accept().await.unwrap();
            let (hdrs, body) = read_full_http_request(&mut sock).await;
            let auth = find_header_ci(&hdrs, "authorization").unwrap_or_default();
            let ct = find_header_ci(&hdrs, "content-type").unwrap_or_default();
            let resp_body = r#"{"ok":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = tx_hawk.send((auth, ct, body));
        });

        let mut hawk_spec = multipart_spec(
            &format!("http://{addr_hawk}"),
            vec![file_part("image", "image", None, Some("a.jpg"), None, true)],
        );
        hawk_spec.auth = Some(AuthSpec {
            profile: AUTH_HAWK.into(),
            hawk: Some(AuthHawkSpec {
                algorithm: "sha256".into(),
                ext: None,
            }),
            ..Default::default()
        });
        let res_hawk = engine
            .invoke(make_input(
                hawk_spec,
                serde_json::json!({ "image": STANDARD.encode(&raw_bin) }),
                ExecuteMode::Business,
                HashMap::from([
                    ("hawk_id".into(), "hid".into()),
                    ("hawk_key".into(), "hkey".into()),
                ]),
            ))
            .await;
        assert!(res_hawk.ok, "{:?}", res_hawk.error_message);
        let (hawk_auth, hawk_ct, hawk_body) = rx_hawk.await.unwrap();
        assert!(hawk_ct.starts_with("multipart/form-data; boundary="));
        let mut hasher = Sha256::new();
        hasher.update(b"hawk.1.payload\nmultipart/form-data\n");
        hasher.update(&hawk_body);
        hasher.update(b"\n");
        let expected_hawk_hash = STANDARD.encode(hasher.finalize());
        assert!(
            hawk_auth.contains(&format!("hash=\"{expected_hawk_hash}\"")),
            "hawk auth={hawk_auth}, expected hash={expected_hawk_hash}"
        );
    }

    #[tokio::test]
    async fn transform_preview_outputs_summary_and_reports_errors() {
        let spec = multipart_spec(
            "http://127.0.0.1",
            vec![
                text_part("filename", "filename", true),
                file_part("image", "image", Some("filename"), None, None, true),
            ],
        );
        let engine = test_engine();

        let ok_res = engine
            .invoke(make_input(
                spec.clone(),
                serde_json::json!({
                    "filename": "face.png",
                    "image": STANDARD.encode([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A])
                }),
                ExecuteMode::TransformPreview,
                HashMap::new(),
            ))
            .await;
        assert!(ok_res.ok);
        let payload = ok_res.payload.expect("preview payload");
        assert_eq!(payload["encoding"], "multipart");
        assert_eq!(payload["parts"].as_array().unwrap().len(), 2);
        let stage = ok_res.stages.last().expect("stage");
        let ct = stage
            .request_summary
            .as_ref()
            .and_then(|s| s.headers_masked.as_ref())
            .and_then(|h| h.get("Content-Type"))
            .expect("content-type header");
        assert!(ct.starts_with("multipart/form-data; boundary=----mazbri-mp-"));

        // Missing required part
        let missing_res = engine
            .invoke(make_input(
                spec.clone(),
                serde_json::json!({ "filename": "face.png" }),
                ExecuteMode::TransformPreview,
                HashMap::new(),
            ))
            .await;
        assert!(!missing_res.ok);
        assert_eq!(
            missing_res.error_code.as_deref(),
            Some(ERR_INVALID_MULTIPART_PAYLOAD)
        );

        // Exceeds 1 MiB
        let big_res = engine
            .invoke(make_input(
                spec,
                serde_json::json!({
                    "filename": "big.bin",
                    "image": STANDARD.encode(vec![0u8; MAX_MULTIPART_DECODED_BYTES + 1])
                }),
                ExecuteMode::TransformPreview,
                HashMap::new(),
            ))
            .await;
        assert!(!big_res.ok);
        assert_eq!(big_res.error_code.as_deref(), Some(ERR_PAYLOAD_TOO_LARGE));
    }
}
