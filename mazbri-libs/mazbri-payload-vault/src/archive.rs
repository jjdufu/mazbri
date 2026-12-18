use crate::envelope::VaultEncryptionMode;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use mazbri_core::channel_egress::BodyMatchRule;
use mazbri_core::num::SaturatingFrom;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub use mazbri_core::num::fnv1a_partition as partition_for;

/// Computes the `Redis` hot-cache TTL in seconds, capping at `hot_cache_max_ttl_secs`.
///
/// Returns `None` if `now_unix_ms` is already past `expires_at_unix_ms + fallback_grace_secs * 1000`.
#[must_use]
pub fn compute_snapshot_redis_ttl_secs(
    expires_at_unix_ms: i64,
    now_unix_ms: i64,
    fallback_grace_secs: u64,
    hot_cache_max_ttl_secs: u64,
) -> Option<usize> {
    let cap = hot_cache_max_ttl_secs.max(1);
    let grace_ms = i64::try_from(fallback_grace_secs)
        .unwrap_or(i64::MAX)
        .saturating_mul(1_000);
    let grace_deadline_ms = expires_at_unix_ms.saturating_add(grace_ms);
    if now_unix_ms > grace_deadline_ms {
        return None;
    }
    let ttl_secs_u64 = if now_unix_ms <= expires_at_unix_ms {
        let remaining_secs = ((expires_at_unix_ms - now_unix_ms) / 1_000).max(1);
        u64::saturating_from(remaining_secs)
            .saturating_add(fallback_grace_secs)
            .min(cap)
    } else {
        let grace_remaining_secs = ((grace_deadline_ms - now_unix_ms) / 1_000).max(1);
        u64::saturating_from(grace_remaining_secs).min(cap)
    };
    Some(usize::saturating_from(ttl_secs_u64.max(1)))
}

/// Computes lowercase hex SHA-256 of raw bytes.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Builds deterministic object key for request-level audit bundles:
/// `v1/audit/{tenant_id}/{product_id}/{YYYYMMDD}/{request_id}_{attempt_order}.mzpv`.
#[must_use]
pub fn build_audit_object_key(
    tenant_id: &str,
    product_id: &str,
    utc_yyyymmdd: &str,
    request_id: &str,
    attempt_order: u32,
) -> String {
    format!("v1/audit/{tenant_id}/{product_id}/{utc_yyyymmdd}/{request_id}_{attempt_order}.mzpv")
}

/// Builds content-addressed object key for `>8 KiB` or PDF response snapshots:
/// `v1/snapshots/{scope_key}/{product_id}/{biz_fingerprint}/{response_sha256}.mzpv`.
#[must_use]
pub fn build_snapshot_object_key(
    scope_key: &str,
    product_id: &str,
    biz_fingerprint: &str,
    response_sha256: &str,
) -> String {
    format!("v1/snapshots/{scope_key}/{product_id}/{biz_fingerprint}/{response_sha256}.mzpv")
}

/// Builds content-addressed object key for archived PDF reports:
/// `v1/reports/{scope_key}/{product_id}/{biz_fingerprint}/{pdf_sha256}.mzpv`.
#[must_use]
pub fn build_report_pdf_object_key(
    scope_key: &str,
    product_id: &str,
    biz_fingerprint: &str,
    pdf_sha256: &str,
) -> String {
    format!("v1/reports/{scope_key}/{product_id}/{biz_fingerprint}/{pdf_sha256}.mzpv")
}

/// Masks sensitive authentication headers (`Authorization`, `X-Api-Key`, `Cookie`,
/// `Proxy-Authorization`, `Set-Cookie`) case-insensitively before persisting into audit bundles.
#[must_use]
pub fn sanitize_audit_headers<'a, I>(headers: I) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut out = BTreeMap::new();
    for (name, value) in headers {
        let lower = name.trim().to_ascii_lowercase();
        if lower.is_empty() {
            continue;
        }
        let redacted = matches!(
            lower.as_str(),
            "authorization" | "x-api-key" | "cookie" | "proxy-authorization" | "set-cookie"
        );
        let sanitized_val = if redacted { "[REDACTED]" } else { value };
        out.entry(lower)
            .and_modify(|existing: &mut String| {
                if !redacted {
                    existing.push_str(", ");
                    existing.push_str(sanitized_val);
                }
            })
            .or_insert_with(|| sanitized_val.to_string());
    }
    out
}

/// Self-contained attachment metadata stored inside [`AuditArchiveBundle`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentManifestEntry {
    pub source: String,
    pub json_path: String,
    pub filename: String,
    pub content_type: String,
    pub sha256: String,
    pub size_bytes: u64,
}

/// Extracted `data:<mime>;base64,<payload>` attachment entry plus decoded bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedDataUriAttachment {
    pub entry: AttachmentManifestEntry,
    pub bytes: Vec<u8>,
}

/// Deterministically scans JSON bytes for `data:<mime>;base64,<payload>` string leaves
/// and returns manifest entries paired with decoded binary payloads.
#[must_use]
pub fn extract_data_uri_attachments(
    json_bytes: &[u8],
    source: &str,
) -> Vec<ExtractedDataUriAttachment> {
    let Ok(root) = serde_json::from_slice::<serde_json::Value>(json_bytes) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    collect_data_uri_attachments(&root, "$", source, &mut out);
    out
}

fn collect_data_uri_attachments(
    value: &serde_json::Value,
    path: &str,
    source: &str,
    out: &mut Vec<ExtractedDataUriAttachment>,
) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                let child_path = format!("{path}.{key}");
                collect_data_uri_attachments(child, &child_path, source, out);
            }
        }
        serde_json::Value::Array(arr) => {
            for (idx, child) in arr.iter().enumerate() {
                let child_path = format!("{path}[{idx}]");
                collect_data_uri_attachments(child, &child_path, source, out);
            }
        }
        serde_json::Value::String(raw) => {
            if let Some((content_type, bytes)) = parse_data_uri_base64(raw) {
                let sha256 = sha256_hex(&bytes);
                let size_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                let idx = out.len() + 1;
                let ext = extension_for_mime(&content_type);
                let filename = format!("{source}_{idx:02}_{}.{ext}", &sha256[..12]);
                out.push(ExtractedDataUriAttachment {
                    entry: AttachmentManifestEntry {
                        source: source.to_string(),
                        json_path: path.to_string(),
                        filename,
                        content_type,
                        sha256,
                        size_bytes,
                    },
                    bytes,
                });
            }
        }
        _ => {}
    }
}

fn parse_data_uri_base64(raw: &str) -> Option<(String, Vec<u8>)> {
    let rest = raw.strip_prefix("data:")?;
    let (meta, b64_raw) = rest.split_once(";base64,")?;
    let content_type = meta.split(';').next().unwrap_or("").trim();
    let normalized_ct = if content_type.is_empty() {
        "application/octet-stream".to_string()
    } else {
        content_type.to_ascii_lowercase()
    };
    let compact: String = b64_raw
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    let decoded = STANDARD.decode(compact).ok()?;
    Some((normalized_ct, decoded))
}

fn extension_for_mime(mime: &str) -> &'static str {
    match mime {
        "application/pdf" => "pdf",
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "text/plain" => "txt",
        "application/json" => "json",
        _ => "bin",
    }
}

/// Request-level audit payload archived in `RustFS` (`v1/audit/...`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditArchiveBundle {
    pub request_id: String,
    pub tenant_id: String,
    pub product_id: String,
    pub attempt_order: u32,
    pub method: String,
    pub path: String,
    pub query: String,
    pub request_headers: BTreeMap<String, String>,
    pub request_body: Vec<u8>,
    pub request_body_sha256: String,
    pub status_code: u16,
    pub response_ct: String,
    pub response_headers: BTreeMap<String, String>,
    pub response_body: Vec<u8>,
    pub response_body_sha256: String,
    pub served_by: String,
    pub recorded_at_unix_ms: i64,
    pub attachments_manifest: Vec<AttachmentManifestEntry>,
}

impl AuditArchiveBundle {
    /// Extracts `data:*;base64,` attachments from `request_body` and `response_body`
    /// into [`Self::attachments_manifest`].
    pub fn populate_attachments_manifest(&mut self) {
        let mut entries = Vec::new();
        entries.extend(
            extract_data_uri_attachments(&self.request_body, "request")
                .into_iter()
                .map(|item| item.entry),
        );
        entries.extend(
            extract_data_uri_attachments(&self.response_body, "response")
                .into_iter()
                .map(|item| item.entry),
        );
        self.attachments_manifest = entries;
    }

    /// Verifies that [`Self::request_body_sha256`] and [`Self::response_body_sha256`]
    /// match the stored body bytes.
    #[must_use]
    pub fn verify_hashes(&self) -> bool {
        sha256_hex(&self.request_body) == self.request_body_sha256
            && sha256_hex(&self.response_body) == self.response_body_sha256
    }
}

/// Self-contained `CBPro` snapshot specification carried on [`PayloadArchiveEvent`] so
/// `mazbri-cbpro-ext-service` can persist snapshots without querying `mazbri_platform` policy tables.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotCaptureSpec {
    pub scope_key: String,
    pub product_id: String,
    pub biz_fingerprint: String,
    pub vault_encryption: VaultEncryptionMode,
    pub cacheable_biz_rule: Option<BodyMatchRule>,
    pub pdf_cache_url_jsonpath: Option<String>,
    pub base_ttl_secs: u64,
    pub status_code: u16,
    pub response_ct: String,
    pub response_sha256: String,
    pub request_id: String,
    pub upstream_at_unix_ms: i64,
    pub expires_at_unix_ms: i64,
}

/// Asynchronous payload archive message published by `mazbri-gateway` to Redpanda.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PayloadArchiveEvent {
    FullAudit {
        tenant_id: String,
        payload_key: String,
        audit_encryption: VaultEncryptionMode,
        bundle: Box<AuditArchiveBundle>,
        snapshot: Option<SnapshotCaptureSpec>,
    },
    SnapshotOnly {
        snapshot: SnapshotCaptureSpec,
        response_body: Vec<u8>,
    },
}

impl PayloadArchiveEvent {
    /// Returns the partition key (`tenant_id` for `FullAudit`, `scope_key` for `SnapshotOnly`).
    #[must_use]
    pub fn partition_key(&self) -> &str {
        match self {
            Self::FullAudit { tenant_id, .. } => tenant_id.as_str(),
            Self::SnapshotOnly { snapshot, .. } => snapshot.scope_key.as_str(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_keys_match_contract_formats() {
        assert_eq!(
            build_audit_object_key("t-1", "8000000001", "20261217", "req-9", 2),
            "v1/audit/t-1/8000000001/20261217/req-9_2.mzpv"
        );
        assert_eq!(
            build_snapshot_object_key("__shared__", "8000000001", "fp123", "sha456"),
            "v1/snapshots/__shared__/8000000001/fp123/sha456.mzpv"
        );
        assert_eq!(
            build_report_pdf_object_key("t-1", "8000000001", "fp123", "pdf789"),
            "v1/reports/t-1/8000000001/fp123/pdf789.mzpv"
        );
    }

    #[test]
    fn sanitize_audit_headers_redacts_sensitive_auth_headers_case_insensitively() {
        let sanitized = sanitize_audit_headers([
            ("Authorization", "Bearer top-secret"),
            ("x-api-key", "ak-secret"),
            ("COOKIE", "sid=123"),
            ("Proxy-Authorization", "Basic xyz"),
            ("Set-Cookie", "a=b; HttpOnly"),
            ("Content-Type", "application/json"),
            ("X-Request-Id", "req-1"),
        ]);

        assert_eq!(
            sanitized.get("authorization").map(String::as_str),
            Some("[REDACTED]")
        );
        assert_eq!(
            sanitized.get("x-api-key").map(String::as_str),
            Some("[REDACTED]")
        );
        assert_eq!(
            sanitized.get("cookie").map(String::as_str),
            Some("[REDACTED]")
        );
        assert_eq!(
            sanitized.get("proxy-authorization").map(String::as_str),
            Some("[REDACTED]")
        );
        assert_eq!(
            sanitized.get("set-cookie").map(String::as_str),
            Some("[REDACTED]")
        );
        assert_eq!(
            sanitized.get("content-type").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(
            sanitized.get("x-request-id").map(String::as_str),
            Some("req-1")
        );
    }

    #[test]
    fn extract_data_uri_attachments_is_deterministic_and_handles_whitespace() {
        let img_b64 = STANDARD.encode(b"\x89PNG\r\n\x1a\npayload");
        let pdf_b64 = STANDARD.encode(b"%PDF-1.4\n...");
        let json = serde_json::json!({
            "files": [
                { "b64": format!("data:image/png;base64, {img_b64}\n") },
                { "b64": "not-a-data-uri" }
            ],
            "doc": format!("data:application/pdf;charset=utf-8;base64,{pdf_b64}")
        });
        let raw = serde_json::to_vec(&json).expect("json");
        let extracted = extract_data_uri_attachments(&raw, "request");
        assert_eq!(extracted.len(), 2);

        // BTreeMap key order visits "doc" before "files".
        assert_eq!(extracted[0].entry.source, "request");
        assert_eq!(extracted[0].entry.json_path, "$.doc");
        assert_eq!(extracted[0].entry.content_type, "application/pdf");
        assert!(
            std::path::Path::new(&extracted[0].entry.filename)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
        );
        assert_eq!(extracted[0].bytes, b"%PDF-1.4\n...");
        assert_eq!(extracted[0].entry.size_bytes, 12);
        assert_eq!(extracted[0].entry.sha256, sha256_hex(b"%PDF-1.4\n..."));

        assert_eq!(extracted[1].entry.json_path, "$.files[0].b64");
        assert_eq!(extracted[1].entry.content_type, "image/png");
        assert!(
            std::path::Path::new(&extracted[1].entry.filename)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
        );
        assert_eq!(extracted[1].bytes, b"\x89PNG\r\n\x1a\npayload");

        assert_eq!(
            extract_data_uri_attachments(b"not-json", "response"),
            Vec::new()
        );
    }

    #[test]
    fn audit_bundle_and_payload_archive_event_json_roundtrip() {
        let req_bytes = serde_json::to_vec(&serde_json::json!({
            "photo": format!("data:image/jpeg;base64,{}", STANDARD.encode(b"jpeg-bytes"))
        }))
        .expect("req");
        let resp_bytes = br#"{"code":0,"ok":true}"#.to_vec();

        let mut bundle = AuditArchiveBundle {
            request_id: "req-1".to_string(),
            tenant_id: "t-1".to_string(),
            product_id: "8000000001".to_string(),
            attempt_order: 1,
            method: "POST".to_string(),
            path: "/v1/verify".to_string(),
            query: String::new(),
            request_headers: sanitize_audit_headers([("Authorization", "Bearer secret")]),
            request_body_sha256: sha256_hex(&req_bytes),
            request_body: req_bytes,
            status_code: 200,
            response_ct: "application/json".to_string(),
            response_headers: BTreeMap::new(),
            response_body_sha256: sha256_hex(&resp_bytes),
            response_body: resp_bytes,
            served_by: "upstream".to_string(),
            recorded_at_unix_ms: 1_767_225_600_000,
            attachments_manifest: Vec::new(),
        };
        bundle.populate_attachments_manifest();
        assert!(bundle.verify_hashes());
        assert_eq!(bundle.attachments_manifest.len(), 1);
        assert_eq!(bundle.attachments_manifest[0].json_path, "$.photo");

        let event = PayloadArchiveEvent::FullAudit {
            tenant_id: "t-1".to_string(),
            payload_key: build_audit_object_key("t-1", "8000000001", "20261217", "req-1", 1),
            audit_encryption: VaultEncryptionMode::TenantSealed,
            bundle: Box::new(bundle),
            snapshot: Some(SnapshotCaptureSpec {
                scope_key: "t-1".to_string(),
                product_id: "8000000001".to_string(),
                biz_fingerprint: "fp-1".to_string(),
                vault_encryption: VaultEncryptionMode::TenantSealed,
                cacheable_biz_rule: Some(BodyMatchRule {
                    path: "$.code".to_string(),
                    equals: vec![serde_json::json!(0)],
                }),
                pdf_cache_url_jsonpath: None,
                base_ttl_secs: 600,
                status_code: 200,
                response_ct: "application/json".to_string(),
                response_sha256: sha256_hex(br#"{"code":0,"ok":true}"#),
                request_id: "req-1".to_string(),
                upstream_at_unix_ms: 1_767_225_600_000,
                expires_at_unix_ms: 1_767_226_200_000,
            }),
        };
        assert_eq!(event.partition_key(), "t-1");
        let serialized = serde_json::to_vec(&event).expect("serialize");
        let decoded: PayloadArchiveEvent =
            serde_json::from_slice(&serialized).expect("deserialize");
        assert_eq!(decoded, event);
    }
}
