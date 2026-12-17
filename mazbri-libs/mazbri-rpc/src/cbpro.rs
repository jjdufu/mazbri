pub use crate::common::HealthResponse;
pub use crate::error::RpcError;
use serde::{Deserialize, Serialize};
use tarpc::service;
pub const MAX_CACHE_PAYLOAD_SIZE: usize = 10 * 1024 * 1024;
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum FallbackSource {
    MemoryCache,
    DatabaseSnapshot,
    StaleResponse,
    None,
}
impl std::fmt::Display for FallbackSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FallbackSource::MemoryCache => write!(f, "memory_cache"),
            FallbackSource::DatabaseSnapshot => write!(f, "database_snapshot"),
            FallbackSource::StaleResponse => write!(f, "stale_response"),
            FallbackSource::None => write!(f, "none"),
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FallbackRequest {
    pub product_id: String,
    pub tenant_id: String,
    pub cache_key: String,
    pub path: String,
    /// Request body snapshot; encoded as JSON text for bincode compatibility.
    #[serde(default, with = "crate::serde_json_value_as_text::option")]
    pub body: Option<serde_json::Value>,
}
impl FallbackRequest {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn validate_payload_size(&self) -> Result<(), String> {
        if let Some(ref body) = self.body {
            let size = serde_json::to_vec(body).map_or(usize::MAX, |v| v.len());
            if size > MAX_CACHE_PAYLOAD_SIZE {
                return Err(format!(
                    "Cache payload too large: {size} bytes (max {MAX_CACHE_PAYLOAD_SIZE} bytes)"
                ));
            }
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FallbackResponse {
    pub available: bool,
    /// Cached snapshot payload; encoded as JSON text for bincode compatibility.
    #[serde(default, with = "crate::serde_json_value_as_text::option")]
    pub data: Option<serde_json::Value>,
    pub source: FallbackSource,
    #[serde(default)]
    pub age_secs: Option<i64>,
    #[serde(default)]
    pub error: Option<RpcError>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreRequest {
    pub product_id: String,
    pub tenant_id: String,
    pub cache_key: String,
    /// Snapshot body; encoded as JSON text for bincode compatibility
    /// (`serde_json::Value` cannot round-trip through bincode's deserializer).
    #[serde(with = "crate::serde_json_value_as_text")]
    pub data: serde_json::Value,
    pub ttl_secs: u64,
    #[serde(default)]
    pub tags: Vec<String>,
}
impl StoreRequest {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn validate_payload_size(&self) -> Result<(), String> {
        let size = serde_json::to_vec(&self.data).map_or(usize::MAX, |v| v.len());
        if size > MAX_CACHE_PAYLOAD_SIZE {
            return Err(format!(
                "Cache payload too large: {size} bytes (max {MAX_CACHE_PAYLOAD_SIZE} bytes)"
            ));
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreResponse {
    pub success: bool,
    pub cache_key: String,
    #[serde(default)]
    pub error: Option<RpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SnapshotLookupRequest {
    pub scope_key: String,
    pub product_id: String,
    pub biz_fingerprint: String,
    pub allow_expired_for_fallback: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum SnapshotPayload {
    None,
    /// `<=8 KiB` inline `MZPV\x01` self-describing sealed bytes.
    Inline {
        #[serde(with = "serde_bytes")]
        sealed_bytes: Vec<u8>,
    },
    /// `>8 KiB` or PDF report: content-addressed object key metadata only; gateway reads `RustFS` directly.
    Vault {
        snapshot_object_key: Option<String>,
        pdf_object_key: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotLookupResponse {
    pub hit: bool,
    pub is_expired: bool,
    pub payload: SnapshotPayload,
    pub response_ct: String,
    pub response_sha256: String,
    pub upstream_at_unix_ms: i64,
    pub expires_at_unix_ms: i64,
    #[serde(default)]
    pub error: Option<RpcError>,
}

/// Shared Redis hot-tier binary cache record (serialized with `bincode::DefaultOptions::new()`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CachedSnapshotRecord {
    pub storage_tier: String,
    #[serde(with = "serde_bytes")]
    pub inline_body: Option<Vec<u8>>,
    pub snapshot_object_key: Option<String>,
    pub pdf_object_key: Option<String>,
    pub pdf_status: String,
    pub response_ct: String,
    pub response_sha256: String,
    pub upstream_at_unix_ms: i64,
    pub expires_at_unix_ms: i64,
}

#[service]
pub trait CBProService {
    async fn get_fallback(request: FallbackRequest) -> FallbackResponse;
    async fn store_response(request: StoreRequest) -> StoreResponse;
    async fn get_snapshot(request: SnapshotLookupRequest) -> SnapshotLookupResponse;
    async fn health() -> HealthResponse;
}

#[cfg(test)]
mod tests {
    use super::*;
    use bincode::Options;

    #[test]
    fn store_request_roundtrips_through_bincode() {
        let opts = bincode::DefaultOptions::new();
        let req = StoreRequest {
            product_id: "p".into(),
            tenant_id: "t".into(),
            cache_key: "k".into(),
            data: serde_json::json!({"status": 200, "data": {"hello": "world"}}),
            ttl_secs: 60,
            tags: vec!["probe".into()],
        };
        let bytes = opts.serialize(&req).expect("serialize");
        let decoded: StoreRequest = opts.deserialize(&bytes).expect("deserialize");
        assert_eq!(decoded.product_id, "p");
        assert_eq!(decoded.data["status"], 200);
        assert_eq!(decoded.data["data"]["hello"], "world");
    }

    #[test]
    fn fallback_request_with_body_roundtrips_through_bincode() {
        let opts = bincode::DefaultOptions::new();
        let req = FallbackRequest {
            product_id: "p".into(),
            tenant_id: "t".into(),
            cache_key: "k".into(),
            path: "/posts".into(),
            body: Some(serde_json::json!({"page": "1"})),
        };
        let bytes = opts.serialize(&req).expect("serialize");
        let decoded: FallbackRequest = opts.deserialize(&bytes).expect("deserialize");
        assert_eq!(decoded.body.unwrap()["page"], "1");
    }

    #[test]
    fn fallback_response_with_data_roundtrips_through_bincode() {
        let opts = bincode::DefaultOptions::new();
        let resp = FallbackResponse {
            available: true,
            data: Some(serde_json::json!({"status": 200})),
            source: FallbackSource::MemoryCache,
            age_secs: Some(3),
            error: None,
        };
        let bytes = opts.serialize(&resp).expect("serialize");
        let decoded: FallbackResponse = opts.deserialize(&bytes).expect("deserialize");
        assert!(decoded.available);
        assert_eq!(decoded.data.unwrap()["status"], 200);
    }

    #[test]
    fn snapshot_rpc_and_cached_record_roundtrip_through_bincode() {
        let opts = bincode::DefaultOptions::new();

        let req = SnapshotLookupRequest {
            scope_key: "__shared__".into(),
            product_id: "8000000001".into(),
            biz_fingerprint: "abcd".into(),
            allow_expired_for_fallback: true,
        };
        let req_bytes = opts.serialize(&req).expect("serialize req");
        let req_dec: SnapshotLookupRequest = opts.deserialize(&req_bytes).expect("deserialize req");
        assert_eq!(req_dec, req);

        for payload in [
            SnapshotPayload::None,
            SnapshotPayload::Inline {
                sealed_bytes: b"MZPV\x01\x01\x02v1ciphertext".to_vec(),
            },
            SnapshotPayload::Vault {
                snapshot_object_key: Some("v1/snapshots/__shared__/8000000001/fp/sha.mzpv".into()),
                pdf_object_key: Some("v1/reports/__shared__/8000000001/fp/pdf.mzpv".into()),
            },
        ] {
            let resp = SnapshotLookupResponse {
                hit: !matches!(payload, SnapshotPayload::None),
                is_expired: false,
                payload: payload.clone(),
                response_ct: "application/json".into(),
                response_sha256: "deadbeef".into(),
                upstream_at_unix_ms: 1_767_225_600_000,
                expires_at_unix_ms: 1_767_226_200_000,
                error: None,
            };
            let bytes = opts.serialize(&resp).expect("serialize resp");
            let dec: SnapshotLookupResponse = opts.deserialize(&bytes).expect("deserialize resp");
            assert_eq!(dec.hit, resp.hit);
            assert_eq!(dec.is_expired, resp.is_expired);
            assert_eq!(dec.payload, payload);
            assert_eq!(dec.response_ct, resp.response_ct);
            assert_eq!(dec.response_sha256, resp.response_sha256);
            assert_eq!(dec.upstream_at_unix_ms, resp.upstream_at_unix_ms);
            assert_eq!(dec.expires_at_unix_ms, resp.expires_at_unix_ms);
            assert!(dec.error.is_none());
        }

        for inline_body in [Some(vec![1, 2, 3, 4]), None] {
            let rec = CachedSnapshotRecord {
                storage_tier: if inline_body.is_some() {
                    "inline".into()
                } else {
                    "vault".into()
                },
                inline_body,
                snapshot_object_key: Some("v1/snapshots/a/b/c/d.mzpv".into()),
                pdf_object_key: None,
                pdf_status: "none".into(),
                response_ct: "application/json".into(),
                response_sha256: "sha".into(),
                upstream_at_unix_ms: 100,
                expires_at_unix_ms: 200,
            };
            let bytes = opts.serialize(&rec).expect("serialize rec");
            let dec: CachedSnapshotRecord = opts.deserialize(&bytes).expect("deserialize rec");
            assert_eq!(dec, rec);
        }
    }
}
