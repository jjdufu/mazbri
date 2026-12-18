//! 多租户隔离幂等状态机：
//! - Redis 键：`{prefix}:idempotency:{tenant_id}:{product_id}:{sha256(method\npath\nfingerprint)}`
//! - 载荷绑定：规范化请求体与参数 SHA-256 不一致时返回 `422 Unprocessable Entity` (`E4221`)
//! - 双层租约：`Processing` 仅持 60s 短锁，附带 `epoch_id`；上游 `>= 400`、异常或客户端取消 Drop 时
//!   经 Lua 脚本校验 `epoch_id` 一致后立即 `DEL` 释放锁；仅 `2xx` 且非降级响应写入 `86400s` 完成记录
//! - 缓存保密：启用传输加密（`encryption_mode != "none"`）时，基于商业根密钥环 `RootMaterialKeyring`
//!   按 `(domain="idempotency", tenant_id)` 派生跨副本确定性 AES-256-GCM 密钥密封响应字节后再入 Redis；
//!   `completed` 记录解封失败严禁删键或重跑上游，阻断双扣与重试风暴。

use super::metrics::GATEWAY_IDEMPOTENCY_UNAVAILABLE_TOTAL;
use super::response::ProxyError;
use super::serializer::SerializedProxyResponse;
use super::validation::{GatewayRequest, canonical_request_sha256};
use crate::crypto::TenantCryptoState;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use mazbri_billing::ServedBy;
use mazbri_core::redis::{RedisClient, RedisScript};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, LazyLock};
use tracing::{debug, error, warn};
use uuid::Uuid;

pub const IDEMPOTENCY_PROCESSING_TTL_SECS: usize = 60;
pub const IDEMPOTENCY_COMPLETED_TTL_SECS: usize = 86_400;
const IDEMPOTENCY_SEAL_DOMAIN: &str = "idempotency";

/// Atomically writes a completed (or `completed_unsealed`) record if and only if
/// the key does not exist or still matches `ARGV[1]` (`"epoch_id":"<uuid>"`).
static COMPLETE_CAS_LUA: LazyLock<RedisScript> = LazyLock::new(|| {
    RedisScript::new(
        r"
local raw = redis.call('GET', KEYS[1])
if not raw or string.find(raw, ARGV[1], 1, true) then
    redis.call('SET', KEYS[1], ARGV[2], 'EX', tonumber(ARGV[3]))
    return 1
end
return 0
",
    )
});

/// Atomically releases a processing lock if and only if the lock is still `"processing"`
/// and owned by `ARGV[1]` (`"epoch_id":"<uuid>"`).
static RELEASE_LOCK_LUA: LazyLock<RedisScript> = LazyLock::new(|| {
    RedisScript::new(
        r#"
local raw = redis.call('GET', KEYS[1])
if not raw then
    return 0
end
if string.find(raw, '"status":"processing"', 1, true) and string.find(raw, ARGV[1], 1, true) then
    return redis.call('DEL', KEYS[1])
end
return 0
"#,
    )
});

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredIdempotencyRecord {
    status: String,
    epoch_id: Uuid,
    payload_sha256: String,
    #[serde(default)]
    http_status: u16,
    #[serde(default)]
    response_bytes: u64,
    #[serde(default)]
    content_type: Option<String>,
    #[serde(default)]
    sealed: bool,
    #[serde(default)]
    pub key_version: Option<String>,
    #[serde(default)]
    body_b64: String,
    #[serde(default)]
    biz_fingerprint: String,
    #[serde(default)]
    served_by: ServedBy,
}

#[derive(Debug, Clone)]
pub(crate) struct ReplayedIdempotencyResponse {
    pub(crate) epoch_id: Uuid,
    pub(crate) serialized: SerializedProxyResponse,
    pub(crate) biz_fingerprint: String,
    pub(crate) served_by: ServedBy,
}

pub(crate) enum IdempotencyCheckOutcome {
    Acquired(IdempotencyInFlightGuard),
    Replay(ReplayedIdempotencyResponse),
}

pub(crate) struct IdempotencyInFlightGuard {
    redis: RedisClient,
    crypto_state: Arc<TenantCryptoState>,
    redis_key: String,
    tenant_id: Uuid,
    epoch_id: Uuid,
    payload_sha256: String,
    committed: bool,
}

impl IdempotencyInFlightGuard {
    #[must_use]
    pub(crate) const fn epoch_id(&self) -> Uuid {
        self.epoch_id
    }

    /// Commits a `2xx` live/direct response with `ttl_secs` retention TTL (clamped for PDF shortlinks).
    pub(crate) async fn complete(
        &mut self,
        serialized: &SerializedProxyResponse,
        encryption_mode: &str,
        biz_fingerprint: String,
        served_by: ServedBy,
        ttl_secs: usize,
    ) {
        self.committed = true;
        let should_seal = encryption_mode != "none";
        let effective_ttl = ttl_secs.clamp(1, IDEMPOTENCY_COMPLETED_TTL_SECS);
        let record = if should_seal {
            match self
                .crypto_state
                .seal_shared_store(
                    IDEMPOTENCY_SEAL_DOMAIN,
                    self.tenant_id,
                    &self.redis_key,
                    &serialized.bytes,
                )
                .await
            {
                Ok((ver, ciphertext)) => StoredIdempotencyRecord {
                    status: "completed".to_string(),
                    epoch_id: self.epoch_id,
                    payload_sha256: self.payload_sha256.clone(),
                    http_status: serialized.status,
                    response_bytes: serialized.response_bytes,
                    content_type: serialized.content_type.clone(),
                    sealed: true,
                    key_version: Some(ver),
                    body_b64: STANDARD.encode(ciphertext),
                    biz_fingerprint,
                    served_by,
                },
                Err(err) => {
                    warn!(
                        redis_key = %self.redis_key,
                        epoch_id = %self.epoch_id,
                        error = %err,
                        "Failed to seal idempotency response; persisting completed_unsealed barrier without releasing lock"
                    );
                    StoredIdempotencyRecord {
                        status: "completed_unsealed".to_string(),
                        epoch_id: self.epoch_id,
                        payload_sha256: self.payload_sha256.clone(),
                        http_status: serialized.status,
                        response_bytes: serialized.response_bytes,
                        content_type: serialized.content_type.clone(),
                        sealed: true,
                        key_version: None,
                        body_b64: String::new(),
                        biz_fingerprint,
                        served_by,
                    }
                }
            }
        } else {
            StoredIdempotencyRecord {
                status: "completed".to_string(),
                epoch_id: self.epoch_id,
                payload_sha256: self.payload_sha256.clone(),
                http_status: serialized.status,
                response_bytes: serialized.response_bytes,
                content_type: serialized.content_type.clone(),
                sealed: false,
                key_version: None,
                body_b64: STANDARD.encode(&serialized.bytes),
                biz_fingerprint,
                served_by,
            }
        };
        self.persist_record_cas(&record, effective_ttl).await;
    }

    async fn persist_record_cas(&self, record: &StoredIdempotencyRecord, effective_ttl: usize) {
        let payload = match serde_json::to_string(record) {
            Ok(json) => json,
            Err(err) => {
                warn!(error = %err, "Failed to serialize completed idempotency record");
                return;
            }
        };
        let args = [
            epoch_json_marker(self.epoch_id),
            payload,
            effective_ttl.to_string(),
        ];
        match self
            .redis
            .invoke_script_i64(
                &COMPLETE_CAS_LUA,
                std::slice::from_ref(&self.redis_key),
                &args,
            )
            .await
        {
            Ok(0) => {
                warn!(
                    redis_key = %self.redis_key,
                    epoch_id = %self.epoch_id,
                    status = %record.status,
                    "Skipped persisting idempotency completion because lock epoch was superseded"
                );
            }
            Ok(_) => {}
            Err(err) => {
                warn!(
                    redis_key = %self.redis_key,
                    epoch_id = %self.epoch_id,
                    status = %record.status,
                    error = %err,
                    "Failed to persist completed idempotency record via CAS"
                );
            }
        }
    }

    /// Explicitly releases the 60s processing lock when upstream returns `>= 400` or errors.
    pub(crate) async fn release_now(&mut self) {
        if self.committed {
            return;
        }
        self.committed = true;
        self.release_redis_lock().await;
    }

    async fn release_redis_lock(&self) {
        let marker = epoch_json_marker(self.epoch_id);
        if let Err(err) = self
            .redis
            .invoke_script_i64(
                &RELEASE_LOCK_LUA,
                std::slice::from_ref(&self.redis_key),
                std::slice::from_ref(&marker),
            )
            .await
        {
            debug!(
                redis_key = %self.redis_key,
                epoch_id = %self.epoch_id,
                error = %err,
                "Failed to release in-flight idempotency lock"
            );
        }
    }
}

impl Drop for IdempotencyInFlightGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        self.committed = true;
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let redis = self.redis.clone();
        let redis_key = self.redis_key.clone();
        let marker = epoch_json_marker(self.epoch_id);
        handle.spawn(async move {
            let _ = redis
                .invoke_script_i64(
                    &RELEASE_LOCK_LUA,
                    std::slice::from_ref(&redis_key),
                    std::slice::from_ref(&marker),
                )
                .await;
        });
    }
}

fn epoch_json_marker(epoch_id: Uuid) -> String {
    format!("\"epoch_id\":\"{epoch_id}\"")
}

#[derive(Clone)]
pub struct IdempotencyManager {
    redis: RedisClient,
    crypto_state: Arc<TenantCryptoState>,
}

impl IdempotencyManager {
    #[must_use]
    pub fn new(redis: RedisClient, crypto_state: TenantCryptoState) -> Self {
        Self {
            redis,
            crypto_state: Arc::new(crypto_state),
        }
    }

    pub(crate) async fn check_or_acquire(
        &self,
        tenant_id: Uuid,
        req: &GatewayRequest,
        fingerprint: &str,
        request_id: &str,
    ) -> Result<IdempotencyCheckOutcome, ProxyError> {
        let redis_key = self.redis.tenant_idempotency_key(
            tenant_id,
            &req.product_id,
            &req.method,
            &req.path,
            fingerprint,
        );
        let payload_sha256 = canonical_request_payload_sha256(req);
        let epoch_id = Uuid::now_v7();
        let processing_record = StoredIdempotencyRecord {
            status: "processing".to_string(),
            epoch_id,
            payload_sha256: payload_sha256.clone(),
            http_status: 0,
            response_bytes: 0,
            content_type: None,
            sealed: false,
            key_version: None,
            body_b64: String::new(),
            biz_fingerprint: String::new(),
            served_by: ServedBy::Upstream,
        };
        let processing_bytes = serde_json::to_vec(&processing_record).map_err(|err| {
            ProxyError::InternalError(format!("serialize idempotency lock failed: {err}"))
        })?;

        for _attempt in 0..2 {
            match self
                .redis
                .set_nx_ex(
                    &redis_key,
                    &processing_bytes,
                    IDEMPOTENCY_PROCESSING_TTL_SECS,
                )
                .await
            {
                Ok(true) => {
                    return Ok(IdempotencyCheckOutcome::Acquired(
                        IdempotencyInFlightGuard {
                            redis: self.redis.clone(),
                            crypto_state: Arc::clone(&self.crypto_state),
                            redis_key,
                            tenant_id,
                            epoch_id,
                            payload_sha256,
                            committed: false,
                        },
                    ));
                }
                Ok(false) => {
                    if let Some(replayed) = self
                        .inspect_existing_record(
                            tenant_id,
                            &redis_key,
                            &payload_sha256,
                            fingerprint,
                            request_id,
                        )
                        .await?
                    {
                        return Ok(IdempotencyCheckOutcome::Replay(replayed));
                    }
                }
                Err(err) => {
                    return Err(idempotency_store_unavailable("SET NX", request_id, &err));
                }
            }
        }

        Err(ProxyError::Conflict(format!(
            "Duplicate request is still processing: {fingerprint}"
        )))
    }

    async fn inspect_existing_record(
        &self,
        tenant_id: Uuid,
        redis_key: &str,
        payload_sha256: &str,
        fingerprint: &str,
        request_id: &str,
    ) -> Result<Option<ReplayedIdempotencyResponse>, ProxyError> {
        let maybe_bytes = self
            .redis
            .get_bytes(redis_key)
            .await
            .map_err(|err| idempotency_store_unavailable("GET", request_id, &err))?;
        let Some(existing_bytes) = maybe_bytes else {
            return Ok(None);
        };
        let existing: StoredIdempotencyRecord =
            serde_json::from_slice(&existing_bytes).map_err(|_| {
                ProxyError::Conflict(format!(
                    "Duplicate request is still processing: {fingerprint}"
                ))
            })?;
        self.inspect_parsed_record(
            tenant_id,
            redis_key,
            payload_sha256,
            fingerprint,
            request_id,
            existing,
        )
        .await
    }

    async fn inspect_parsed_record(
        &self,
        tenant_id: Uuid,
        redis_key: &str,
        payload_sha256: &str,
        fingerprint: &str,
        request_id: &str,
        existing: StoredIdempotencyRecord,
    ) -> Result<Option<ReplayedIdempotencyResponse>, ProxyError> {
        if existing.payload_sha256 != payload_sha256 {
            return Err(ProxyError::UnprocessableEntity(
                "Idempotency fingerprint reused with a different request payload".to_string(),
            ));
        }
        if existing.status == "completed_unsealed" {
            error!(
                request_id = %request_id,
                tenant_id = %tenant_id,
                redis_key = %redis_key,
                "Idempotency record completed without sealed body; refusing to delete or re-execute upstream"
            );
            return Err(ProxyError::ServiceUnavailable(
                "Completed idempotency response unavailable".to_string(),
            ));
        }
        if existing.status != "completed" {
            return Err(ProxyError::Conflict(format!(
                "Duplicate request is still processing: {fingerprint}"
            )));
        }
        match self
            .decode_replay_body(tenant_id, redis_key, &existing)
            .await
        {
            Ok(plain_bytes) => {
                let response_bytes = if existing.response_bytes > 0 {
                    existing.response_bytes
                } else {
                    plain_bytes.len() as u64
                };
                Ok(Some(ReplayedIdempotencyResponse {
                    epoch_id: existing.epoch_id,
                    serialized: SerializedProxyResponse {
                        status: existing.http_status,
                        success: (200..300).contains(&existing.http_status),
                        response_bytes,
                        content_type: existing.content_type,
                        bytes: plain_bytes,
                    },
                    biz_fingerprint: existing.biz_fingerprint,
                    served_by: existing.served_by,
                }))
            }
            Err(err) => {
                error!(
                    request_id = %request_id,
                    tenant_id = %tenant_id,
                    redis_key = %redis_key,
                    error = %err,
                    "Failed to unseal completed idempotency record; refusing to delete or re-execute upstream"
                );
                Err(ProxyError::ServiceUnavailable(
                    "Completed idempotency response unavailable".to_string(),
                ))
            }
        }
    }

    async fn decode_replay_body(
        &self,
        tenant_id: Uuid,
        redis_key: &str,
        record: &StoredIdempotencyRecord,
    ) -> Result<Vec<u8>, String> {
        let decoded = STANDARD
            .decode(&record.body_b64)
            .map_err(|err| format!("base64 decode failed: {err}"))?;
        if !record.sealed {
            return Ok(decoded);
        }
        let key_version = record
            .key_version
            .as_deref()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| "missing key_version on sealed idempotency record".to_string())?;
        self.crypto_state
            .open_shared_store(
                key_version,
                IDEMPOTENCY_SEAL_DOMAIN,
                tenant_id,
                redis_key,
                &decoded,
            )
            .await
            .map_err(|err| err.to_string())
    }
}

fn idempotency_store_unavailable(
    op: &str,
    request_id: &str,
    error: &impl std::fmt::Display,
) -> ProxyError {
    GATEWAY_IDEMPOTENCY_UNAVAILABLE_TOTAL.inc();
    error!(
        request_id = %request_id,
        op,
        error = %error,
        "Idempotency Redis store unavailable; failing closed with 503"
    );
    ProxyError::IdempotencyUnavailable {
        retry_after_secs: 1,
    }
}

#[must_use]
pub(crate) fn canonical_request_payload_sha256(req: &GatewayRequest) -> String {
    canonical_request_sha256(req, None, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;
    use mazbri_core::crypto::supplier_secrets::RootMaterialKeyring;

    #[test]
    fn canonical_payload_hash_is_order_independent_and_detects_mutations() {
        let req1: GatewayRequest = serde_json::from_str(
            r#"{"product_id":"8000000001","path":"/v1/check","method":"post","query":{"b":"2","a":"1"},"body":{"y":2,"x":{"k2":"v2","k1":"v1"}}}"#,
        )
        .unwrap();
        let req2: GatewayRequest = serde_json::from_str(
            r#"{"product_id":"8000000001","path":"/v1/check","method":"POST","query":{"a":"1","b":"2"},"body":{"x":{"k1":"v1","k2":"v2"},"y":2}}"#,
        )
        .unwrap();
        let req_mutated: GatewayRequest = serde_json::from_str(
            r#"{"product_id":"8000000001","path":"/v1/check","method":"POST","query":{"a":"1","b":"2"},"body":{"x":{"k1":"TAMPERED","k2":"v2"},"y":2}}"#,
        )
        .unwrap();

        assert_eq!(
            canonical_request_payload_sha256(&req1),
            canonical_request_payload_sha256(&req2)
        );
        assert_ne!(
            canonical_request_payload_sha256(&req1),
            canonical_request_payload_sha256(&req_mutated)
        );
    }

    #[tokio::test]
    async fn multi_replica_keyring_sealing_isolates_tenants_and_fails_closed_without_retry_after() {
        let redis = RedisClient::unconnected("redis://127.0.0.1:1").unwrap();
        let kr1 = RootMaterialKeyring::from_raw_keys(
            Some("v1".into()),
            true,
            [("v1".into(), [0x11u8; 32])],
        )
        .unwrap();
        let kr2 = RootMaterialKeyring::from_raw_keys(
            Some("v2".into()),
            true,
            [("v1".into(), [0x11u8; 32]), ("v2".into(), [0x22u8; 32])],
        )
        .unwrap();
        let mgr_replica_a = IdempotencyManager::new(
            redis.clone(),
            TenantCryptoState::for_test_with_keyring(redis.clone(), kr1),
        );
        let mgr_replica_b = IdempotencyManager::new(
            redis.clone(),
            TenantCryptoState::for_test_with_keyring(redis.clone(), kr2),
        );
        let tenant_a = Uuid::new_v4();
        let tenant_b = Uuid::new_v4();

        let key_a = redis.tenant_idempotency_key(tenant_a, "8000000001", "POST", "/v1", "fp-same");
        let key_b = redis.tenant_idempotency_key(tenant_b, "8000000001", "POST", "/v1", "fp-same");
        assert_ne!(key_a, key_b);

        let secret_body =
            br#"{"success":true,"data":{"id_card":"110101199001011234"},"status":200}"#;
        let (key_version, sealed) = mgr_replica_a
            .crypto_state
            .seal_shared_store(IDEMPOTENCY_SEAL_DOMAIN, tenant_a, &key_a, secret_body)
            .await
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&sealed).contains("110101199001011234"),
            "Redis ciphertext must not expose plaintext payload"
        );
        let record = StoredIdempotencyRecord {
            status: "completed".into(),
            epoch_id: Uuid::now_v7(),
            payload_sha256: "abc".into(),
            http_status: 200,
            response_bytes: secret_body.len() as u64,
            content_type: Some("application/json".into()),
            sealed: true,
            key_version: Some(key_version),
            body_b64: STANDARD.encode(&sealed),
            biz_fingerprint: "fp-biz".into(),
            served_by: ServedBy::CbproInline,
        };
        assert_eq!(
            mgr_replica_b
                .decode_replay_body(tenant_a, &key_a, &record)
                .await
                .unwrap(),
            secret_body
        );
        assert!(
            mgr_replica_b
                .decode_replay_body(tenant_b, &key_a, &record)
                .await
                .is_err(),
            "cross-tenant AAD mismatch must fail decryption"
        );

        let unseal_err_resp =
            ProxyError::ServiceUnavailable("Completed idempotency response unavailable".into())
                .into_response();
        assert_eq!(
            unseal_err_resp.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(
            unseal_err_resp
                .headers()
                .get(axum::http::header::RETRY_AFTER)
                .is_none(),
            "ServiceUnavailable must not attach Retry-After: 1"
        );
    }

    #[tokio::test]
    async fn completed_unsealed_fails_closed_with_503_for_same_payload_and_422_for_mismatch() {
        let redis = RedisClient::unconnected("redis://127.0.0.1:1").unwrap();
        let kr = RootMaterialKeyring::from_raw_keys(
            Some("v1".into()),
            true,
            [("v1".into(), [0x11u8; 32])],
        )
        .unwrap();
        let mgr = IdempotencyManager::new(
            redis.clone(),
            TenantCryptoState::for_test_with_keyring(redis, kr),
        );
        let tenant_id = Uuid::new_v4();
        let unsealed_record = StoredIdempotencyRecord {
            status: "completed_unsealed".into(),
            epoch_id: Uuid::now_v7(),
            payload_sha256: "same-payload".into(),
            http_status: 200,
            response_bytes: 128,
            content_type: Some("application/json".into()),
            sealed: true,
            key_version: None,
            body_b64: String::new(),
            biz_fingerprint: "biz-fp".into(),
            served_by: ServedBy::Upstream,
        };

        let same_err = mgr
            .inspect_parsed_record(
                tenant_id,
                "k1",
                "same-payload",
                "fp-1",
                "req-1",
                unsealed_record.clone(),
            )
            .await
            .expect_err("completed_unsealed must fail closed");
        let resp = same_err.into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            resp.headers()
                .get(axum::http::header::RETRY_AFTER)
                .is_none()
        );

        let diff_err = mgr
            .inspect_parsed_record(
                tenant_id,
                "k1",
                "different-payload",
                "fp-1",
                "req-2",
                unsealed_record,
            )
            .await
            .expect_err("payload mismatch must return 422");
        assert_eq!(
            diff_err.into_response().status(),
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[tokio::test]
    async fn legacy_redis_record_with_response_body_sha256_deserializes_and_replays() {
        let redis = RedisClient::unconnected("redis://127.0.0.1:1").unwrap();
        let kr = RootMaterialKeyring::from_raw_keys(
            Some("v1".into()),
            true,
            [("v1".into(), [0x22u8; 32])],
        )
        .unwrap();
        let mgr = IdempotencyManager::new(
            redis.clone(),
            TenantCryptoState::for_test_with_keyring(redis.clone(), kr),
        );
        let tenant_id = Uuid::now_v7();
        let epoch_id = Uuid::now_v7();
        let redis_key =
            redis.tenant_idempotency_key(tenant_id, "8000000001", "POST", "/v1", "fp-legacy");
        let plain = br#"{"success":true,"data":{"ok":1},"status":200}"#;
        let (key_version, sealed) = mgr
            .crypto_state
            .seal_shared_store(IDEMPOTENCY_SEAL_DOMAIN, tenant_id, &redis_key, plain)
            .await
            .unwrap();
        let legacy_json = serde_json::json!({
            "status": "completed",
            "epoch_id": epoch_id,
            "payload_sha256": "same-payload",
            "http_status": 200,
            "response_bytes": plain.len(),
            "content_type": "application/json",
            "sealed": true,
            "key_version": key_version,
            "body_b64": STANDARD.encode(&sealed),
            "response_body_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "biz_fingerprint": "biz-fp-legacy",
            "served_by": "upstream"
        })
        .to_string();
        let parsed: StoredIdempotencyRecord =
            serde_json::from_str(&legacy_json).expect("legacy JSON must ignore removed field");
        let replayed = mgr
            .inspect_parsed_record(
                tenant_id,
                &redis_key,
                "same-payload",
                "fp-legacy",
                "req-legacy",
                parsed,
            )
            .await
            .expect("inspect ok")
            .expect("replay returned");
        assert_eq!(replayed.epoch_id, epoch_id);
        assert_eq!(replayed.serialized.bytes, plain);
        assert_eq!(replayed.biz_fingerprint, "biz-fp-legacy");
        assert_eq!(replayed.served_by, ServedBy::Upstream);
    }
}
