use crate::gateway::ProxyError;
use crate::gateway::validation::GatewayRequest;
use crate::gateway::validation::GatewayRequestPayload;
use chrono::Utc;
use mazbri_core::crypto::supplier_secrets::{RootMaterialKeyring, install_root_material_keyring};
use mazbri_core::crypto::tenant_key::{
    fetch_root_protection_keyring, unwrap_and_verify_tenant_key_with_keyring,
};
use mazbri_core::crypto::transport::{
    EnvelopeDirection, OpenEnvelopeWithKeysParams, SealEnvelopeWithKeysParams,
    TransportCryptoError, TransportEnvelope, TransportKeyMaterial, open_envelope_with_keys,
    seal_envelope_with_keys,
};
use mazbri_core::crypto::{
    AlgorithmId, AlgorithmRegistry, CryptoError, TenantTransportProfile, TransportMode,
    parse_algorithm_id,
};
use mazbri_core::metrics::{MetricsBuilder, REGISTRY, register_collector_once};
use mazbri_core::redis::RedisClient;
use prometheus::{CounterVec, HistogramOpts, HistogramVec};
use serde::Deserialize;
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tracing::{Instrument as _, info, warn};
use uuid::Uuid;

const CRYPTO_PROFILE_COLD_WAIT_BUDGET: Duration = Duration::from_millis(400);
const CRYPTO_PROFILE_BG_HARD_TIMEOUT: Duration = Duration::from_secs(2);
const CRYPTO_KEY_COLD_WAIT_BUDGET: Duration = Duration::from_millis(400);
const CRYPTO_KEY_BG_HARD_TIMEOUT: Duration = Duration::from_secs(2);

pub static GATEWAY_CRYPTO_CACHE_TOTAL: std::sync::LazyLock<CounterVec> =
    std::sync::LazyLock::new(|| {
        MetricsBuilder::new().counter(
            "gateway_crypto_cache_total",
            "Gateway tenant crypto cache hits and misses",
            &["cache", "result"],
        )
    });

pub static GATEWAY_CRYPTO_MAINTENANCE_TOTAL: std::sync::LazyLock<CounterVec> =
    std::sync::LazyLock::new(|| {
        MetricsBuilder::new().counter(
            "gateway_crypto_maintenance_total",
            "Gateway tenant crypto warmup and refresh results",
            &["task", "result"],
        )
    });

pub static GATEWAY_CRYPTO_MAINTENANCE_SECONDS: std::sync::LazyLock<HistogramVec> =
    std::sync::LazyLock::new(|| {
        HistogramVec::new(
            HistogramOpts::new(
                "gateway_crypto_maintenance_seconds",
                "Gateway tenant crypto warmup and refresh duration",
            )
            .buckets(vec![
                0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
            ]),
            &["task", "result"],
        )
        .expect("valid metric definition for gateway tenant crypto maintenance")
    });

pub static GATEWAY_CRYPTO_LOOKUP_SECONDS: std::sync::LazyLock<HistogramVec> =
    std::sync::LazyLock::new(|| {
        HistogramVec::new(
            HistogramOpts::new(
                "gateway_crypto_lookup_seconds",
                "Gateway tenant crypto profile and key lookup duration",
            )
            .buckets(vec![
                0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0,
            ]),
            &["cache", "result"],
        )
        .expect("valid metric definition for gateway tenant crypto lookup")
    });

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn register_crypto_metrics() -> Result<(), prometheus::Error> {
    register_collector_once(&REGISTRY, Box::new(GATEWAY_CRYPTO_CACHE_TOTAL.clone()))?;
    register_collector_once(
        &REGISTRY,
        Box::new(GATEWAY_CRYPTO_MAINTENANCE_TOTAL.clone()),
    )?;
    register_collector_once(
        &REGISTRY,
        Box::new(GATEWAY_CRYPTO_MAINTENANCE_SECONDS.clone()),
    )?;
    register_collector_once(&REGISTRY, Box::new(GATEWAY_CRYPTO_LOOKUP_SECONDS.clone()))?;
    Ok(())
}

#[derive(Debug, Clone, Deserialize, sqlx::FromRow)]
pub struct TenantCryptoProfile {
    pub encryption_mode: String,
    pub suite: Option<String>,
    pub data_alg: Option<String>,
    pub mac_alg: Option<String>,
    pub require_signature: bool,
    pub allow_insecure: bool,
    pub nonce_ttl_seconds: i32,
    pub clock_skew_seconds: i32,
}

impl TenantCryptoProfile {
    /// 将 DB 行映射为 [`TenantTransportProfile`]（算法 id 为闭集 kebab-case）。
    ///
    /// # Errors
    ///
    /// mode / 算法字符串非法、legacy 未放行时返回清晰的 `ProxyError`。
    pub fn transport_profile(&self) -> Result<TenantTransportProfile, ProxyError> {
        let mode = parse_transport_mode(&self.encryption_mode)?;
        let data_alg = parse_optional_alg(self.data_alg.as_deref(), "data_alg")?;
        let mac_alg = parse_optional_alg(self.mac_alg.as_deref(), "mac_alg")?;
        let nonce_ttl_secs = u32::try_from(self.nonce_ttl_seconds).map_err(|_| {
            ProxyError::InternalError("tenant crypto nonce_ttl_seconds must be >= 0".to_string())
        })?;
        let clock_skew_secs = u32::try_from(self.clock_skew_seconds).map_err(|_| {
            ProxyError::InternalError("tenant crypto clock_skew_seconds must be >= 0".to_string())
        })?;
        let profile = TenantTransportProfile {
            mode,
            suite: self.suite.clone(),
            data_alg,
            mac_alg,
            require_signature: self.require_signature,
            allow_insecure: self.allow_insecure,
            nonce_ttl_secs,
            clock_skew_secs,
        };
        profile
            .validate(AlgorithmRegistry::global())
            .map_err(map_crypto_profile_error)?;
        Ok(profile)
    }
}

#[derive(Debug, Clone, Deserialize, sqlx::FromRow)]
pub struct TenantCryptoKey {
    pub tenant_id: Uuid,
    pub encrypted_secret_key: String,
    pub secret_key_digest: String,
}

#[derive(Debug, Clone, Deserialize, sqlx::FromRow)]
struct TenantCryptoSnapshotRow {
    pub tenant_id: Uuid,
    pub encryption_mode: String,
    pub suite: Option<String>,
    pub data_alg: Option<String>,
    pub mac_alg: Option<String>,
    pub require_signature: bool,
    pub allow_insecure: bool,
    pub nonce_ttl_seconds: i32,
    pub clock_skew_seconds: i32,
    pub encrypted_secret_key: Option<String>,
    pub secret_key_digest: Option<String>,
}

#[derive(Debug, Clone, Default)]
/// Per-stage durations in microseconds.
pub struct TenantCryptoTiming {
    pub profile: u64,
    pub nonce: u64,
}

#[derive(Debug, Clone)]
pub enum CachedProfileError {
    BadRequest(String),
    Forbidden(String),
    Internal(String),
}

impl CachedProfileError {
    fn from_proxy_error(err: ProxyError) -> Self {
        match err {
            ProxyError::BadRequest(msg) => Self::BadRequest(msg),
            ProxyError::Forbidden(msg) => Self::Forbidden(msg),
            other => Self::Internal(other.to_string()),
        }
    }

    fn into_proxy_error(self) -> ProxyError {
        match self {
            Self::BadRequest(msg) => ProxyError::BadRequest(msg),
            Self::Forbidden(msg) => ProxyError::Forbidden(msg),
            Self::Internal(msg) => ProxyError::InternalError(msg),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParsedTransportProfile {
    pub profile: TenantTransportProfile,
    pub data_alg: Option<AlgorithmId>,
    pub mac_alg: Option<AlgorithmId>,
}

#[derive(Debug, Clone)]
pub struct CachedTenantCryptoProfile {
    pub raw: TenantCryptoProfile,
    pub tenant_id_str: Arc<str>,
    pub parsed: Result<Arc<ParsedTransportProfile>, CachedProfileError>,
}

impl CachedTenantCryptoProfile {
    #[must_use]
    pub fn from_db(tenant_id: Uuid, raw: TenantCryptoProfile) -> Self {
        let tenant_id_str: Arc<str> = Arc::from(tenant_id.to_string());
        let parsed = raw
            .transport_profile()
            .and_then(|profile| {
                let (data_alg, mac_alg) =
                    profile.effective_algs().map_err(map_crypto_profile_error)?;
                Ok(Arc::new(ParsedTransportProfile {
                    profile,
                    data_alg,
                    mac_alg,
                }))
            })
            .map_err(CachedProfileError::from_proxy_error);
        Self {
            raw,
            tenant_id_str,
            parsed,
        }
    }

    #[must_use]
    pub fn encryption_mode(&self) -> &str {
        &self.raw.encryption_mode
    }

    /// # Errors
    ///
    /// 若缓存中的租户加密配置本身非法，按原状态码映射返回对应 [`ProxyError`]。
    pub fn parsed_transport(&self) -> Result<&ParsedTransportProfile, ProxyError> {
        match &self.parsed {
            Ok(parsed) => Ok(parsed.as_ref()),
            Err(err) => Err(err.clone().into_proxy_error()),
        }
    }
}

pub struct CachedTenantKeyMaterial {
    derived: Option<TransportKeyMaterial>,
}

impl std::fmt::Debug for CachedTenantKeyMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedTenantKeyMaterial")
            .field("has_derived", &self.derived.is_some())
            .finish_non_exhaustive()
    }
}

impl CachedTenantKeyMaterial {
    #[must_use]
    pub fn new(tenant_id_str: &str, master_key: &[u8]) -> Self {
        let derived = TransportKeyMaterial::derive(master_key, tenant_id_str).ok();
        Self { derived }
    }

    fn enc_key(
        &self,
        direction: EnvelopeDirection,
        data_alg: AlgorithmId,
    ) -> Result<&[u8], TransportCryptoError> {
        self.derived
            .as_ref()
            .ok_or(TransportCryptoError::InvalidKeyLength)?
            .enc_key(direction, data_alg)
    }

    fn mac_key(&self, direction: EnvelopeDirection) -> Result<&[u8], TransportCryptoError> {
        Ok(self
            .derived
            .as_ref()
            .ok_or(TransportCryptoError::InvalidKeyLength)?
            .mac_key(direction))
    }
}

pub struct DecryptedRequestContext {
    pub req: GatewayRequest,
    pub crypto_profile: CachedTenantCryptoProfile,
    pub tenant_key: Option<Arc<CachedTenantKeyMaterial>>,
    pub request_was_encrypted: bool,
    pub timing: TenantCryptoTiming,
}

#[derive(Debug, Clone)]
enum KeyLookupError {
    Forbidden(String),
    Unavailable(String),
    Internal(String),
}

impl KeyLookupError {
    fn into_proxy_error(self) -> ProxyError {
        match self {
            Self::Forbidden(msg) => ProxyError::Forbidden(msg),
            Self::Unavailable(msg) => ProxyError::ServiceUnavailable(msg),
            Self::Internal(msg) => ProxyError::InternalError(msg),
        }
    }
}

struct InflightSlot<T, E> {
    slot_id: u64,
    rx: watch::Receiver<Option<Result<T, E>>>,
}

struct InflightCleanupGuard<T, E> {
    inflight: Arc<Mutex<HashMap<Uuid, InflightSlot<T, E>>>>,
    tenant_id: Uuid,
    slot_id: u64,
    tx: watch::Sender<Option<Result<T, E>>>,
    on_cancel: fn() -> E,
    sent: bool,
}

impl<T, E> Drop for InflightCleanupGuard<T, E> {
    fn drop(&mut self) {
        {
            let mut map = self.inflight.lock().unwrap_or_else(PoisonError::into_inner);
            if map
                .get(&self.tenant_id)
                .is_some_and(|slot| slot.slot_id == self.slot_id)
            {
                map.remove(&self.tenant_id);
            }
        }
        if !self.sent {
            let _ = self.tx.send(Some(Err((self.on_cancel)())));
        }
    }
}

type SharedKeyMaterial = Arc<CachedTenantKeyMaterial>;
type KeyLookupRx = watch::Receiver<Option<Result<SharedKeyMaterial, KeyLookupError>>>;
type ProfileInflightMap =
    Arc<Mutex<HashMap<Uuid, InflightSlot<CachedTenantCryptoProfile, String>>>>;
type KeyInflightMap = Arc<Mutex<HashMap<Uuid, InflightSlot<SharedKeyMaterial, KeyLookupError>>>>;

#[derive(Clone)]
pub struct TenantCryptoState {
    db: Arc<PgPool>,
    profile_cache: moka::future::Cache<Uuid, CachedTenantCryptoProfile>,
    profile_inflight: ProfileInflightMap,
    profile_next_slot_id: Arc<AtomicU64>,
    key_cache: moka::sync::Cache<Uuid, SharedKeyMaterial>,
    key_inflight: KeyInflightMap,
    key_next_slot_id: Arc<AtomicU64>,
    root_material_cache: moka::sync::Cache<String, Arc<RootMaterialKeyring>>,
    root_material_refresh_lock: Arc<tokio::sync::Mutex<()>>,
    keyring_provider: mazbri_payload_vault::KeyringProvider,
    http_client: reqwest::Client,
    redis: RedisClient,
    cert_service_url: String,
    cert_service_token: String,
}

impl TenantCryptoState {
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn new(
        db: Arc<PgPool>,
        redis: RedisClient,
        cert_service_url: &str,
        cert_service_token: String,
    ) -> anyhow::Result<Self> {
        let http_client = mazbri_core::net::build_internal_http_client(
            Duration::from_secs(30),
            Duration::from_secs(5),
        )?;
        let keyring_provider = mazbri_payload_vault::KeyringProvider::new(
            cert_service_url,
            cert_service_token.clone(),
        )
        .map_err(|e| anyhow::anyhow!("failed to create KeyringProvider: {e}"))?;
        Ok(Self {
            db,
            profile_cache: moka::future::Cache::builder()
                .max_capacity(100_000)
                .support_invalidation_closures()
                .time_to_live(Duration::from_mins(15))
                .build(),
            profile_inflight: Arc::new(Mutex::new(HashMap::new())),
            profile_next_slot_id: Arc::new(AtomicU64::new(1)),
            key_cache: moka::sync::Cache::builder()
                .max_capacity(100_000)
                .support_invalidation_closures()
                .time_to_live(Duration::from_mins(15))
                .build(),
            key_inflight: Arc::new(Mutex::new(HashMap::new())),
            key_next_slot_id: Arc::new(AtomicU64::new(1)),
            root_material_cache: moka::sync::Cache::builder()
                .max_capacity(1)
                .time_to_live(Duration::from_secs(300))
                .build(),
            root_material_refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            keyring_provider,
            http_client,
            redis,
            cert_service_url: cert_service_url.to_string(),
            cert_service_token,
        })
    }

    #[must_use]
    pub fn keyring_provider(&self) -> &mazbri_payload_vault::KeyringProvider {
        &self.keyring_provider
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn for_test_with_keyring(redis: RedisClient, keyring: RootMaterialKeyring) -> Self {
        let db = Arc::new(
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .connect_lazy("postgres://postgres:postgres@127.0.0.1:1/mazbri")
                .expect("lazy test pg pool"),
        );
        let state = Self::new(db, redis, "http://127.0.0.1:1", "test-token".to_string())
            .expect("test TenantCryptoState");
        let arc_kr = Arc::new(keyring);
        state
            .root_material_cache
            .insert("active".to_string(), Arc::clone(&arc_kr));
        state.keyring_provider.store(arc_kr);
        state
    }

    /// 使用商业根材料密钥环密封网关共享存储载荷（响应缓存 / 幂等 / 熔断降级快照）。
    ///
    /// # Errors
    ///
    /// 根密钥环不可用或 AEAD 密封失败时返回错误。
    pub async fn seal_shared_store(
        &self,
        domain: &str,
        tenant_id: Uuid,
        storage_key: &str,
        plaintext: &[u8],
    ) -> Result<(String, Vec<u8>), ProxyError> {
        let keyring = self.root_materials().await?;
        keyring
            .seal_shared_store(domain, &tenant_id.to_string(), storage_key, plaintext)
            .map_err(|err| ProxyError::InternalError(format!("shared store seal failed: {err}")))
    }

    /// 使用商业根材料密钥环解封网关共享存储载荷；遇未知 `key_version` 自动热拉取一次密钥环重试。
    ///
    /// # Errors
    ///
    /// 密钥版本缺失、刷新失败、AAD 不匹配或认证标签失败时返回错误。
    pub async fn open_shared_store(
        &self,
        key_version: &str,
        domain: &str,
        tenant_id: Uuid,
        storage_key: &str,
        blob: &[u8],
    ) -> Result<Vec<u8>, ProxyError> {
        let tenant_str = tenant_id.to_string();
        let mut keyring = self.root_materials().await?;
        if !keyring.has_key_version(key_version) {
            self.refresh_root_material_cache().await?;
            keyring = self.root_materials().await?;
        }
        keyring
            .open_shared_store(key_version, domain, &tenant_str, storage_key, blob)
            .map_err(|err| ProxyError::InternalError(format!("shared store open failed: {err}")))
    }

    /// 解密回调订阅密钥（`enc:v3:` 绑定 AAD `("callback_subscription", subscription_id, "secret_key")`）。
    ///
    /// - 仅接受 `enc:v3:` 密文格式；未加密明文或旧格式均返回 [`mazbri_callback::SecretResolveError::Permanent`]；
    /// - 遇冷启动根密钥环为空或未知 `key_version` 自动触发 `refresh_root_material_cache()` 拉取；
    /// - 证书中心暂不可达等瞬态拉取报错返回 [`mazbri_callback::SecretResolveError::Transient`]，
    ///   由 `CallbackWorker` 转入指数退避重试，严禁 0 次重试永久判死。
    ///
    /// # Errors
    ///
    /// 密钥环不可用/刷新失败时返回 `Transient`，密文格式非法或 AAD/认证标签校验失败时返回 `Permanent`。
    pub async fn decrypt_callback_secret(
        &self,
        subscription_id: Uuid,
        stored_secret: &str,
    ) -> Result<String, mazbri_callback::SecretResolveError> {
        use mazbri_callback::{
            CALLBACK_SECRET_AAD_FIELD_NAME, CALLBACK_SECRET_AAD_OWNER_KIND, SecretResolveError,
        };
        use mazbri_core::crypto::supplier_secrets::{
            ENCRYPTED_PREFIX, decrypt_secret_with_aad, is_encrypted_secret,
        };

        if !is_encrypted_secret(stored_secret) {
            return Err(SecretResolveError::Permanent(
                "callback secret must be encrypted with enc:v3 format".to_string(),
            ));
        }

        let rest = &stored_secret[ENCRYPTED_PREFIX.len()..];
        let Some((key_version, _)) = rest.split_once(':') else {
            return Err(SecretResolveError::Permanent(
                "invalid enc:v3 callback secret format (missing key_version)".to_string(),
            ));
        };
        if key_version.is_empty() {
            return Err(SecretResolveError::Permanent(
                "invalid enc:v3 callback secret format (empty key_version)".to_string(),
            ));
        }

        let mut keyring = self.root_materials().await.map_err(|err| {
            SecretResolveError::Transient(format!("root keyring unavailable: {err}"))
        })?;
        if !keyring.has_key_version(key_version) {
            self.refresh_root_material_cache().await.map_err(|err| {
                SecretResolveError::Transient(format!(
                    "root keyring refresh failed for key_version '{key_version}': {err}"
                ))
            })?;
            keyring = self.root_materials().await.map_err(|err| {
                SecretResolveError::Transient(format!(
                    "root keyring unavailable after refresh: {err}"
                ))
            })?;
            if !keyring.has_key_version(key_version) {
                return Err(SecretResolveError::Transient(format!(
                    "root material key_version '{key_version}' still unavailable after refresh"
                )));
            }
        }

        let sub_id = subscription_id.to_string();
        decrypt_secret_with_aad(
            stored_secret,
            &keyring,
            CALLBACK_SECRET_AAD_OWNER_KIND,
            &sub_id,
            CALLBACK_SECRET_AAD_FIELD_NAME,
        )
        .map_err(|err| SecretResolveError::Permanent(err.to_string()))
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn profile(&self, tenant_id: Uuid) -> Result<CachedTenantCryptoProfile, ProxyError> {
        let lookup_started_at = Instant::now();
        if let Some(profile) = self.profile_cache.get(&tenant_id).await {
            record_crypto_cache_result("profile", "hit");
            record_crypto_lookup_duration("profile", "hit", lookup_started_at.elapsed());
            return Ok(profile);
        }

        let miss_span = tracing::info_span!("crypto_profile_lookup", tenant_id = %tenant_id);
        let mut rx = self.spawn_profile_singleflight(tenant_id);
        let result = if let Ok(Ok(guard)) = tokio::time::timeout(
            CRYPTO_PROFILE_COLD_WAIT_BUDGET,
            rx.wait_for(Option::is_some),
        )
        .instrument(miss_span)
        .await
        {
            match guard.as_ref() {
                Some(Ok(profile)) => Ok(profile.clone()),
                Some(Err(err)) => {
                    warn!(
                        tenant_id = %tenant_id,
                        error = %err,
                        "Tenant crypto profile lookup failed"
                    );
                    Err(ProxyError::ServiceUnavailable(
                        "tenant crypto profile temporarily unavailable".to_string(),
                    ))
                }
                None => Err(ProxyError::ServiceUnavailable(
                    "tenant crypto profile temporarily unavailable".to_string(),
                )),
            }
        } else {
            warn!(
                tenant_id = %tenant_id,
                budget_ms = CRYPTO_PROFILE_COLD_WAIT_BUDGET.as_millis(),
                "Tenant crypto profile lookup timed out"
            );
            Err(ProxyError::ServiceUnavailable(
                "tenant crypto profile temporarily unavailable".to_string(),
            ))
        };
        record_crypto_cache_result("profile", "miss");
        record_crypto_lookup_duration("profile", "miss", lookup_started_at.elapsed());
        result
    }

    fn spawn_profile_singleflight(
        &self,
        tenant_id: Uuid,
    ) -> watch::Receiver<Option<Result<CachedTenantCryptoProfile, String>>> {
        let (slot_id, tx, rx) = {
            let mut map = self
                .profile_inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = map.get(&tenant_id) {
                return existing.rx.clone();
            }
            let slot_id = self.profile_next_slot_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = watch::channel(None);
            map.insert(
                tenant_id,
                InflightSlot {
                    slot_id,
                    rx: rx.clone(),
                },
            );
            (slot_id, tx, rx)
        };

        let mut guard = InflightCleanupGuard {
            inflight: Arc::clone(&self.profile_inflight),
            tenant_id,
            slot_id,
            tx,
            on_cancel: || "cancelled".to_string(),
            sent: false,
        };
        let state = self.clone();
        tokio::spawn(async move {
            let fetched = match tokio::time::timeout(
                CRYPTO_PROFILE_BG_HARD_TIMEOUT,
                state.fetch_and_materialize_profile(tenant_id),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => Err(format!(
                    "tenant crypto profile DB lookup timed out after {}ms",
                    CRYPTO_PROFILE_BG_HARD_TIMEOUT.as_millis()
                )),
            };
            if let Ok(ref profile) = fetched {
                state.profile_cache.insert(tenant_id, profile.clone()).await;
            }
            {
                let mut map = guard
                    .inflight
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if map
                    .get(&tenant_id)
                    .is_some_and(|slot| slot.slot_id == slot_id)
                {
                    map.remove(&tenant_id);
                }
            }
            guard.sent = true;
            let _ = guard.tx.send(Some(fetched));
        });
        rx
    }

    async fn fetch_and_materialize_profile(
        &self,
        tenant_id: Uuid,
    ) -> Result<CachedTenantCryptoProfile, String> {
        let snapshot = self
            .load_profile_snapshot(tenant_id)
            .await
            .map_err(|err| err.to_string())?;
        let Some(snapshot) = snapshot else {
            return Ok(CachedTenantCryptoProfile::from_db(
                tenant_id,
                TenantCryptoProfile {
                    encryption_mode: "none".to_string(),
                    suite: None,
                    data_alg: None,
                    mac_alg: None,
                    require_signature: false,
                    allow_insecure: false,
                    nonce_ttl_seconds: 660,
                    clock_skew_seconds: 300,
                },
            ));
        };
        let profile =
            CachedTenantCryptoProfile::from_db(tenant_id, Self::profile_from_snapshot(&snapshot));
        if let Some(key_row) = Self::key_from_snapshot(&snapshot)
            && let Err(error) = self.materialize_key_row_with_root(&key_row).await
        {
            warn!(
                tenant_id = %tenant_id,
                error = %error,
                "Tenant crypto key warmup failed"
            );
        }
        Ok(profile)
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn warm_start(&self) -> Result<(), ProxyError> {
        let mut last_error: Option<ProxyError> = None;
        let root_started_at = Instant::now();
        if let Err(error) = self.refresh_root_material_cache().await {
            record_crypto_maintenance("root_material_warmup", "error", root_started_at.elapsed());
            warn!(error = %error, "Tenant crypto root material warmup failed");
            last_error = Some(error);
        } else {
            record_crypto_maintenance("root_material_warmup", "success", root_started_at.elapsed());
        }
        let snapshot_started_at = Instant::now();
        if let Err(error) = self.refresh_active_crypto_snapshot_cache().await {
            record_crypto_maintenance("snapshot_warmup", "error", snapshot_started_at.elapsed());
            warn!(error = %error, "Tenant crypto snapshot warmup failed");
            last_error = Some(error);
        } else {
            record_crypto_maintenance("snapshot_warmup", "success", snapshot_started_at.elapsed());
        }
        let sm2_started_at = Instant::now();
        match tokio::task::spawn_blocking(mazbri_core::crypto::warm_sm2).await {
            Ok(warm_elapsed) => {
                record_crypto_maintenance("sm2_table_warmup", "success", sm2_started_at.elapsed());
                info!(
                    elapsed_ms = warm_elapsed.as_millis(),
                    wall_ms = sm2_started_at.elapsed().as_millis(),
                    "SM2 precompute table (g_table) warmed before ready"
                );
            }
            Err(error) => {
                record_crypto_maintenance("sm2_table_warmup", "error", sm2_started_at.elapsed());
                warn!(error = %error, "SM2 precompute table warmup task failed");
                last_error = Some(ProxyError::InternalError(format!(
                    "SM2 warm_sm2 spawn_blocking join failed: {error}"
                )));
            }
        }
        if let Some(error) = last_error {
            return Err(error);
        }
        Ok(())
    }

    #[must_use]
    pub fn spawn_background_tasks(&self) -> Vec<tokio::task::JoinHandle<()>> {
        let snapshot_state = self.clone();
        let root_state = self.clone();
        vec![
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(30));
                loop {
                    interval.tick().await;
                    let started_at = Instant::now();
                    match snapshot_state.refresh_active_crypto_snapshot_cache().await {
                        Ok(()) => {
                            record_crypto_maintenance(
                                "snapshot_refresh",
                                "success",
                                started_at.elapsed(),
                            );
                        }
                        Err(error) => {
                            record_crypto_maintenance(
                                "snapshot_refresh",
                                "error",
                                started_at.elapsed(),
                            );
                            warn!(error = %error, "Tenant crypto snapshot refresh failed");
                        }
                    }
                }
            }),
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(240));
                loop {
                    interval.tick().await;
                    let started_at = Instant::now();
                    match root_state.refresh_root_material_cache().await {
                        Ok(()) => {
                            record_crypto_maintenance(
                                "root_material_refresh",
                                "success",
                                started_at.elapsed(),
                            );
                        }
                        Err(error) => {
                            record_crypto_maintenance(
                                "root_material_refresh",
                                "error",
                                started_at.elapsed(),
                            );
                            warn!(error = %error, "Tenant crypto root material refresh failed");
                        }
                    }
                }
            }),
        ]
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn refresh_active_crypto_snapshot_cache(&self) -> Result<(), ProxyError> {
        let snapshots = sqlx::query_as::<_, TenantCryptoSnapshotRow>(
            r"
            SELECT p.tenant_id, p.encryption_mode, p.suite, p.data_alg, p.mac_alg,
                p.require_signature, p.allow_insecure,
                p.nonce_ttl_seconds, p.clock_skew_seconds,
                k.encrypted_secret_key, k.secret_key_digest
            FROM tenant_crypto_profiles p
            LEFT JOIN tenant_crypto_keys k
                ON k.tenant_id = p.tenant_id
            ORDER BY p.tenant_id
            ",
        )
        .fetch_all(self.db.as_ref())
        .await
        .map_err(|error| {
            ProxyError::InternalError(format!("crypto snapshot refresh failed: {error}"))
        })?;
        let mut active_tenants = HashSet::with_capacity(snapshots.len());
        let mut usable_key_tenants = HashSet::with_capacity(snapshots.len());
        let has_encrypted_snapshot = snapshots.iter().any(|s| s.encryption_mode != "none");
        let root_keyring = if has_encrypted_snapshot {
            match self.root_materials().await {
                Ok(keyring) => Some(keyring),
                Err(error) => {
                    warn!(error = %error, "Tenant crypto root material lookup failed during snapshot refresh");
                    None
                }
            }
        } else {
            None
        };
        for snapshot in snapshots {
            active_tenants.insert(snapshot.tenant_id);
            let profile = CachedTenantCryptoProfile::from_db(
                snapshot.tenant_id,
                Self::profile_from_snapshot(&snapshot),
            );
            self.profile_cache.insert(snapshot.tenant_id, profile).await;
            if snapshot.encryption_mode == "none" {
                continue;
            }
            if let Some(key_row) = Self::key_from_snapshot(&snapshot) {
                usable_key_tenants.insert(key_row.tenant_id);
                if let Some(keyring) = root_keyring.as_deref() {
                    match Self::materialize_key_row(&key_row, keyring) {
                        Ok(key) => {
                            self.key_cache.insert(key_row.tenant_id, key);
                        }
                        Err(error) => {
                            warn!(
                                tenant_id = %key_row.tenant_id,
                                error = %error,
                                "Tenant crypto key refresh failed"
                            );
                        }
                    }
                } else {
                    warn!(
                        tenant_id = %snapshot.tenant_id,
                        "Tenant crypto key refresh skipped because root material cache was unavailable"
                    );
                }
            } else if matches!(snapshot.encryption_mode.as_str(), "request" | "full") {
                warn!(
                    tenant_id = %snapshot.tenant_id,
                    "Tenant crypto key row was not found during snapshot refresh"
                );
            }
        }
        self.evict_stale_crypto_caches(active_tenants, usable_key_tenants);
        Ok(())
    }

    fn evict_stale_crypto_caches(
        &self,
        active_tenants: HashSet<Uuid>,
        usable_key_tenants: HashSet<Uuid>,
    ) {
        let usable_cache_keys = Arc::new(usable_key_tenants);
        if let Err(error) = self.key_cache.invalidate_entries_if({
            let usable_cache_keys = Arc::clone(&usable_cache_keys);
            move |tenant_id, _| !usable_cache_keys.contains(tenant_id)
        }) {
            warn!(
                error = %error,
                "Tenant crypto key cache invalidation closure is unavailable"
            );
        }

        let active_tenants = Arc::new(active_tenants);
        let invalidate_result = self.profile_cache.invalidate_entries_if({
            let active_tenants = Arc::clone(&active_tenants);
            move |tenant_id, _| !active_tenants.contains(tenant_id)
        });
        if let Err(error) = invalidate_result {
            warn!(
                error = %error,
                "Tenant crypto profile cache invalidation closure is unavailable"
            );
        }
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn refresh_root_material_cache(&self) -> Result<(), ProxyError> {
        let cache_key = "active".to_string();
        let _guard = self.root_material_refresh_lock.lock().await;
        let keyring = self.fetch_and_install_keyring().await?;
        self.root_material_cache.insert(cache_key, keyring);
        Ok(())
    }

    async fn load_profile_snapshot(
        &self,
        tenant_id: Uuid,
    ) -> Result<Option<TenantCryptoSnapshotRow>, ProxyError> {
        sqlx::query_as::<_, TenantCryptoSnapshotRow>(
            r"
            SELECT p.tenant_id, p.encryption_mode, p.suite, p.data_alg, p.mac_alg,
                p.require_signature, p.allow_insecure,
                p.nonce_ttl_seconds, p.clock_skew_seconds,
                k.encrypted_secret_key, k.secret_key_digest
            FROM tenant_crypto_profiles p
            LEFT JOIN tenant_crypto_keys k
                ON k.tenant_id = p.tenant_id
            WHERE p.tenant_id = $1
            ",
        )
        .bind(tenant_id)
        .fetch_optional(self.db.as_ref())
        .await
        .map_err(|error| {
            ProxyError::InternalError(format!("crypto profile lookup failed: {error}"))
        })
    }

    fn profile_from_snapshot(snapshot: &TenantCryptoSnapshotRow) -> TenantCryptoProfile {
        TenantCryptoProfile {
            encryption_mode: snapshot.encryption_mode.clone(),
            suite: snapshot.suite.clone(),
            data_alg: snapshot.data_alg.clone(),
            mac_alg: snapshot.mac_alg.clone(),
            require_signature: snapshot.require_signature,
            allow_insecure: snapshot.allow_insecure,
            nonce_ttl_seconds: snapshot.nonce_ttl_seconds,
            clock_skew_seconds: snapshot.clock_skew_seconds,
        }
    }

    fn key_from_snapshot(snapshot: &TenantCryptoSnapshotRow) -> Option<TenantCryptoKey> {
        Some(TenantCryptoKey {
            tenant_id: snapshot.tenant_id,
            encrypted_secret_key: snapshot.encrypted_secret_key.clone()?,
            secret_key_digest: snapshot.secret_key_digest.clone()?,
        })
    }

    fn materialize_key_row(
        row: &TenantCryptoKey,
        keyring: &RootMaterialKeyring,
    ) -> Result<SharedKeyMaterial, ProxyError> {
        let tenant_id_str = row.tenant_id.to_string();
        let key = unwrap_and_verify_tenant_key_with_keyring(
            &row.encrypted_secret_key,
            &tenant_id_str,
            &row.secret_key_digest,
            keyring,
        )
        .map_err(|_| ProxyError::Forbidden("Invalid encrypted request".to_string()))?;
        Ok(Arc::new(CachedTenantKeyMaterial::new(
            &tenant_id_str,
            key.as_slice(),
        )))
    }

    async fn materialize_key_row_with_root(
        &self,
        row: &TenantCryptoKey,
    ) -> Result<SharedKeyMaterial, ProxyError> {
        let keyring = self.root_materials().await?;
        if let Ok(key) = Self::materialize_key_row(row, &keyring) {
            self.key_cache.insert(row.tenant_id, Arc::clone(&key));
            return Ok(key);
        }
        self.refresh_root_material_cache().await?;
        let refreshed = self.root_materials().await?;
        let key = Self::materialize_key_row(row, &refreshed)?;
        self.key_cache.insert(row.tenant_id, Arc::clone(&key));
        Ok(key)
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn decrypt_request_value(
        &self,
        tenant_id: Uuid,
        body: GatewayRequestPayload,
        http_path: &str,
    ) -> Result<DecryptedRequestContext, ProxyError> {
        let mut timing = TenantCryptoTiming::default();
        let profile_started_at = Instant::now();
        let profile = self.profile(tenant_id).await?;
        timing.profile = mazbri_core::num::micros_u64(profile_started_at.elapsed());
        match body {
            GatewayRequestPayload::Plain(req) => {
                if profile.encryption_mode() != "none" {
                    return Err(ProxyError::BadRequest(
                        "Encrypted request envelope is required".to_string(),
                    ));
                }
                Ok(DecryptedRequestContext {
                    req,
                    crypto_profile: profile,
                    tenant_key: None,
                    request_was_encrypted: false,
                    timing,
                })
            }
            GatewayRequestPayload::Encrypted(envelope) => {
                if profile.encryption_mode() == "none" {
                    return Err(ProxyError::BadRequest(
                        "Encrypted envelope is not allowed when encryption_mode=none".to_string(),
                    ));
                }
                let parsed = profile.parsed_transport()?;
                let data_alg = parsed.data_alg.ok_or_else(|| {
                    ProxyError::BadRequest(
                        "invalid transport envelope/profile: profile has no data_alg".to_string(),
                    )
                })?;
                validate_nonce(&envelope)?;
                validate_timestamp(&envelope, profile.raw.clock_skew_seconds)?;
                let tenant_key = self.tenant_key(tenant_id).await?;
                let enc_key = tenant_key
                    .enc_key(EnvelopeDirection::ClientToGateway, data_alg)
                    .map_err(map_transport_crypto_error)?;
                let mac_key = parsed
                    .mac_alg
                    .map(|_| tenant_key.mac_key(EnvelopeDirection::ClientToGateway))
                    .transpose()
                    .map_err(map_transport_crypto_error)?;
                let plaintext = open_envelope_with_keys(OpenEnvelopeWithKeysParams {
                    profile: &parsed.profile,
                    data_alg,
                    mac_alg: parsed.mac_alg,
                    registry: AlgorithmRegistry::global(),
                    enc_key,
                    mac_key,
                    direction: EnvelopeDirection::ClientToGateway,
                    tenant_id: &profile.tenant_id_str,
                    http_path,
                    envelope: &envelope,
                })
                .map_err(map_transport_crypto_error)?;
                self.check_nonce(
                    tenant_id,
                    &envelope,
                    profile.raw.nonce_ttl_seconds,
                    profile.raw.clock_skew_seconds,
                    &mut timing,
                )
                .await?;
                let mut req =
                    serde_json::from_slice::<GatewayRequest>(&plaintext).map_err(|_| {
                        ProxyError::BadRequest("Decrypted request body is invalid".to_string())
                    })?;
                req.normalize();
                Ok(DecryptedRequestContext {
                    req,
                    crypto_profile: profile,
                    tenant_key: Some(tenant_key),
                    request_was_encrypted: true,
                    timing,
                })
            }
        }
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn encrypt_response_bytes(
        &self,
        tenant_id: Uuid,
        profile: &CachedTenantCryptoProfile,
        cached_key: Option<&Arc<CachedTenantKeyMaterial>>,
        plaintext: &[u8],
        http_path: &str,
    ) -> Result<TransportEnvelope, ProxyError> {
        if profile.encryption_mode() != "full" {
            return Err(ProxyError::InternalError(
                "response encryption requires encryption_mode=full".to_string(),
            ));
        }
        let parsed = profile.parsed_transport()?;
        let data_alg = parsed.data_alg.ok_or_else(|| {
            ProxyError::BadRequest(
                "invalid transport envelope/profile: missing data_alg".to_string(),
            )
        })?;
        let fetched_key;
        let tenant_key: &CachedTenantKeyMaterial = if let Some(key) = cached_key {
            key.as_ref()
        } else {
            fetched_key = self.tenant_key(tenant_id).await?;
            fetched_key.as_ref()
        };
        let enc_key = tenant_key
            .enc_key(EnvelopeDirection::GatewayToClient, data_alg)
            .map_err(map_transport_crypto_error)?;
        let mac_key = parsed
            .mac_alg
            .map(|_| tenant_key.mac_key(EnvelopeDirection::GatewayToClient))
            .transpose()
            .map_err(map_transport_crypto_error)?;
        seal_envelope_with_keys(SealEnvelopeWithKeysParams {
            profile: &parsed.profile,
            data_alg,
            mac_alg: parsed.mac_alg,
            registry: AlgorithmRegistry::global(),
            enc_key,
            mac_key,
            direction: EnvelopeDirection::GatewayToClient,
            tenant_id: &profile.tenant_id_str,
            http_path,
            plaintext,
            timestamp: Utc::now().timestamp(),
        })
        .map_err(map_transport_crypto_error)
    }

    async fn tenant_key(&self, tenant_id: Uuid) -> Result<SharedKeyMaterial, ProxyError> {
        let started_at = Instant::now();
        if let Some(key) = self.key_cache.get(&tenant_id) {
            record_crypto_cache_result("key", "hit");
            record_crypto_lookup_duration("key", "hit", started_at.elapsed());
            return Ok(key);
        }
        let miss_span = tracing::info_span!("crypto_key_lookup", tenant_id = %tenant_id);
        let mut rx = self.spawn_key_singleflight(tenant_id);
        let result = if let Ok(Ok(guard)) =
            tokio::time::timeout(CRYPTO_KEY_COLD_WAIT_BUDGET, rx.wait_for(Option::is_some))
                .instrument(miss_span)
                .await
        {
            match guard.as_ref() {
                Some(Ok(key)) => Ok(Arc::clone(key)),
                Some(Err(err)) => Err(err.clone().into_proxy_error()),
                None => Err(ProxyError::ServiceUnavailable(
                    "tenant crypto key temporarily unavailable".to_string(),
                )),
            }
        } else {
            warn!(
                tenant_id = %tenant_id,
                budget_ms = CRYPTO_KEY_COLD_WAIT_BUDGET.as_millis(),
                "Tenant crypto key lookup timed out"
            );
            Err(ProxyError::ServiceUnavailable(
                "tenant crypto key temporarily unavailable".to_string(),
            ))
        };
        record_crypto_cache_result("key", "miss");
        record_crypto_lookup_duration("key", "miss", started_at.elapsed());
        result
    }

    fn spawn_key_singleflight(&self, tenant_id: Uuid) -> KeyLookupRx {
        let (slot_id, tx, rx) = {
            let mut map = self
                .key_inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = map.get(&tenant_id) {
                return existing.rx.clone();
            }
            let slot_id = self.key_next_slot_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = watch::channel(None);
            map.insert(
                tenant_id,
                InflightSlot {
                    slot_id,
                    rx: rx.clone(),
                },
            );
            (slot_id, tx, rx)
        };

        let mut guard = InflightCleanupGuard {
            inflight: Arc::clone(&self.key_inflight),
            tenant_id,
            slot_id,
            tx,
            on_cancel: || {
                KeyLookupError::Unavailable("tenant crypto key lookup cancelled".to_string())
            },
            sent: false,
        };
        let state = self.clone();
        tokio::spawn(async move {
            let fetched = match tokio::time::timeout(
                CRYPTO_KEY_BG_HARD_TIMEOUT,
                state.fetch_and_materialize_key(tenant_id),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => Err(KeyLookupError::Unavailable(format!(
                    "tenant crypto key DB lookup timed out after {}ms",
                    CRYPTO_KEY_BG_HARD_TIMEOUT.as_millis()
                ))),
            };
            if let Ok(ref key) = fetched {
                state.key_cache.insert(tenant_id, Arc::clone(key));
            }
            {
                let mut map = guard
                    .inflight
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if map
                    .get(&tenant_id)
                    .is_some_and(|slot| slot.slot_id == slot_id)
                {
                    map.remove(&tenant_id);
                }
            }
            guard.sent = true;
            let _ = guard.tx.send(Some(fetched));
        });
        rx
    }

    async fn fetch_and_materialize_key(
        &self,
        tenant_id: Uuid,
    ) -> Result<SharedKeyMaterial, KeyLookupError> {
        let row = sqlx::query_as::<_, TenantCryptoKey>(
            r"
            SELECT tenant_id, encrypted_secret_key, secret_key_digest
            FROM tenant_crypto_keys
            WHERE tenant_id = $1
            ",
        )
        .bind(tenant_id)
        .fetch_optional(self.db.as_ref())
        .await
        .map_err(|error| KeyLookupError::Internal(format!("crypto key lookup failed: {error}")))?
        .ok_or_else(|| KeyLookupError::Forbidden("Invalid encrypted request".to_string()))?;

        let mut keyring = self
            .root_materials()
            .await
            .map_err(|err| KeyLookupError::Internal(err.to_string()))?;
        let key = if let Ok(materialized) = Self::materialize_key_row(&row, &keyring) {
            materialized
        } else {
            self.refresh_root_material_cache()
                .await
                .map_err(|err| KeyLookupError::Internal(err.to_string()))?;
            keyring = self
                .root_materials()
                .await
                .map_err(|err| KeyLookupError::Internal(err.to_string()))?;
            Self::materialize_key_row(&row, &keyring)
                .map_err(|err| KeyLookupError::Internal(err.to_string()))?
        };
        Ok(key)
    }

    async fn fetch_and_install_keyring(&self) -> Result<Arc<RootMaterialKeyring>, ProxyError> {
        let protection = fetch_root_protection_keyring(
            &self.http_client,
            &self.cert_service_url,
            &self.cert_service_token,
        )
        .await
        .map_err(|error| {
            ProxyError::InternalError(format!("tenant crypto root keyring fetch failed: {error}"))
        })?;
        let keyring =
            RootMaterialKeyring::from_protection_keyring(&protection).map_err(|error| {
                ProxyError::InternalError(format!(
                    "tenant crypto root keyring decode failed: {error}"
                ))
            })?;
        install_root_material_keyring(keyring.clone());
        let arc_keyring = Arc::new(keyring);
        self.keyring_provider.store(Arc::clone(&arc_keyring));
        Ok(arc_keyring)
    }

    async fn root_materials(&self) -> Result<Arc<RootMaterialKeyring>, ProxyError> {
        let cache_key = "active".to_string();
        if let Some(keyring) = self.root_material_cache.get(&cache_key) {
            return Ok(keyring);
        }
        let _guard = self.root_material_refresh_lock.lock().await;
        if let Some(keyring) = self.root_material_cache.get(&cache_key) {
            return Ok(keyring);
        }
        let keyring = self.fetch_and_install_keyring().await?;
        self.root_material_cache
            .insert(cache_key, Arc::clone(&keyring));
        Ok(keyring)
    }

    async fn check_nonce(
        &self,
        tenant_id: Uuid,
        envelope: &TransportEnvelope,
        ttl_seconds: i32,
        clock_skew_seconds: i32,
        timing: &mut TenantCryptoTiming,
    ) -> Result<(), ProxyError> {
        let started_at = Instant::now();
        let effective_ttl = effective_nonce_ttl_seconds(ttl_seconds, clock_skew_seconds);
        // 仅允许确定性断连时做单次新连接恢复；超时绝不重试，防止服务端已落盘后被误判为 409 重放。
        let result = self
            .redis
            .set_nonce_in_bucket_if_absent(
                tenant_id,
                envelope.timestamp,
                &envelope.nonce,
                effective_ttl,
            )
            .await;
        timing.nonce = mazbri_core::num::micros_u64(started_at.elapsed());
        let inserted = result.map_err(|error| {
            warn!(%tenant_id, error = %error, "nonce redis operation failed");
            ProxyError::ServiceUnavailable("nonce verification temporarily unavailable".to_string())
        })?;
        if !inserted {
            return Err(ProxyError::Conflict(
                "Duplicate encrypted request".to_string(),
            ));
        }
        Ok(())
    }

    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn redis_health(&self) -> anyhow::Result<()> {
        self.redis
            .ping()
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))
    }
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn load_platform_hs256_jwt_keys(
    db: &PgPool,
) -> Result<Vec<(String, crate::auth::JwtKeyEntry)>, sqlx::Error> {
    let rows = sqlx::query_as::<_, PlatformSigningKeyRow>(
        r"
        SELECT kid, material, not_before, not_after
        FROM platform_signing_keys
        WHERE purpose = 'jwt' AND alg = 'HS256' AND status IN ('active', 'retiring')
        ",
    )
    .fetch_all(db)
    .await?;
    let now = Utc::now();
    Ok(rows
        .into_iter()
        .filter(|row| row.not_after.is_none_or(|ts| now < ts))
        .map(|row| {
            (
                row.kid,
                crate::auth::JwtKeyEntry {
                    secret: row.material,
                    not_before: row.not_before,
                    not_after: row.not_after,
                },
            )
        })
        .collect())
}

#[derive(Debug, Clone, Deserialize, sqlx::FromRow)]
struct PlatformSigningKeyRow {
    pub kid: String,
    pub material: String,
    pub not_before: Option<chrono::DateTime<Utc>>,
    pub not_after: Option<chrono::DateTime<Utc>>,
}

fn record_crypto_cache_result(cache: &'static str, result: &'static str) {
    GATEWAY_CRYPTO_CACHE_TOTAL
        .with_label_values(&[cache, result])
        .inc();
}

fn record_crypto_lookup_duration(cache: &'static str, result: &'static str, duration: Duration) {
    GATEWAY_CRYPTO_LOOKUP_SECONDS
        .with_label_values(&[cache, result])
        .observe(duration.as_secs_f64());
}

fn record_crypto_maintenance(task: &'static str, result: &'static str, duration: Duration) {
    GATEWAY_CRYPTO_MAINTENANCE_TOTAL
        .with_label_values(&[task, result])
        .inc();
    GATEWAY_CRYPTO_MAINTENANCE_SECONDS
        .with_label_values(&[task, result])
        .observe(duration.as_secs_f64());
}

fn effective_nonce_ttl_seconds(ttl_seconds: i32, clock_skew_seconds: i32) -> i32 {
    let min_ttl = clock_skew_seconds
        .max(0)
        .saturating_mul(2)
        .saturating_add(60);
    ttl_seconds.max(min_ttl)
}

fn validate_nonce(envelope: &TransportEnvelope) -> Result<(), ProxyError> {
    let nonce = envelope.nonce.as_bytes();
    if !(8..=128).contains(&nonce.len()) || !nonce.iter().all(|b| (0x21..=0x7E).contains(b)) {
        return Err(ProxyError::BadRequest(
            "Encrypted request nonce must be 8..=128 visible ASCII bytes".to_string(),
        ));
    }
    Ok(())
}

fn validate_timestamp(
    envelope: &TransportEnvelope,
    clock_skew_seconds: i32,
) -> Result<(), ProxyError> {
    let now = Utc::now().timestamp();
    let skew = u64::try_from(clock_skew_seconds).unwrap_or(0);
    if now.abs_diff(envelope.timestamp) > skew {
        return Err(ProxyError::Forbidden(
            "Encrypted request timestamp outside allowed clock skew".to_string(),
        ));
    }
    Ok(())
}

fn parse_transport_mode(raw: &str) -> Result<TransportMode, ProxyError> {
    match raw {
        "none" => Ok(TransportMode::None),
        "request" => Ok(TransportMode::Request),
        "full" => Ok(TransportMode::Full),
        other => Err(ProxyError::BadRequest(format!(
            "unsupported encryption_mode '{other}' (expected none|request|full)"
        ))),
    }
}

fn parse_optional_alg(raw: Option<&str>, field: &str) -> Result<Option<AlgorithmId>, ProxyError> {
    match raw {
        None => Ok(None),
        Some(value) => parse_algorithm_id(value).map(Some).map_err(|error| match error {
            CryptoError::UnknownAlgorithmId { raw } => ProxyError::BadRequest(format!(
                "unsupported {field} '{raw}' (legacy uppercase/aliases are denied; use kebab-case closed-set id)"
            )),
            other => ProxyError::BadRequest(format!("invalid {field}: {other}")),
        }),
    }
}

fn map_crypto_profile_error(error: CryptoError) -> ProxyError {
    match error {
        CryptoError::LegacyNotAllowed { id } => ProxyError::Forbidden(format!(
            "legacy algorithm denied (allow_insecure=false): {id}"
        )),
        CryptoError::UnknownAlgorithmId { raw } => ProxyError::BadRequest(format!(
            "unsupported algorithm '{raw}' (closed-set kebab-case required)"
        )),
        CryptoError::NotRegistered { id } => {
            ProxyError::BadRequest(format!("unsupported algorithm '{id}' (not registered)"))
        }
        CryptoError::UnknownSuite { name } => {
            ProxyError::BadRequest(format!("unsupported suite '{name}'"))
        }
        CryptoError::InvalidProfile { reason } => {
            ProxyError::BadRequest(format!("invalid tenant transport profile: {reason}"))
        }
        other => ProxyError::BadRequest(format!("invalid tenant transport profile: {other}")),
    }
}

fn map_transport_crypto_error(
    error: mazbri_core::crypto::transport::TransportCryptoError,
) -> ProxyError {
    use mazbri_core::crypto::transport::TransportCryptoError;
    match error {
        TransportCryptoError::UnsupportedAlgorithm => ProxyError::BadRequest(
            "unsupported transport algorithm (closed-set kebab-case required; legacy aliases denied)"
                .to_string(),
        ),
        TransportCryptoError::Crypto(inner) => map_crypto_profile_error(inner),
        TransportCryptoError::InvalidProfile(reason) => ProxyError::BadRequest(format!(
            "invalid transport envelope/profile: {reason}"
        )),
        TransportCryptoError::SignatureMismatch => {
            ProxyError::Forbidden("Invalid encrypted request signature".to_string())
        }
        TransportCryptoError::DecryptFailed | TransportCryptoError::InvalidCiphertext => {
            ProxyError::BadRequest("Invalid encrypted request body".to_string())
        }
        TransportCryptoError::InvalidKeyLength | TransportCryptoError::InvalidIv => {
            ProxyError::BadRequest("Invalid encrypted request envelope".to_string())
        }
        TransportCryptoError::InvalidSignature => {
            ProxyError::BadRequest("Invalid encrypted request signature encoding".to_string())
        }
        TransportCryptoError::EncryptFailed => {
            ProxyError::InternalError("failed to encrypt transport envelope".to_string())
        }
    }
}

#[cfg(test)]
mod transport_profile_tests {
    use super::{
        TenantCryptoProfile, map_crypto_profile_error, map_transport_crypto_error,
        parse_optional_alg, parse_transport_mode,
    };
    use crate::gateway::ProxyError;
    use mazbri_core::crypto::transport::{
        EnvelopeDirection, OpenEnvelopeWithKeysParams, SealEnvelopeWithKeysParams,
        TransportCryptoError, TransportKeyMaterial, open_envelope_with_keys,
        seal_envelope_with_keys,
    };
    use mazbri_core::crypto::{
        AlgorithmId, AlgorithmRegistry, CryptoError, SUITE_AES_256_GCM, TransportMode,
    };

    fn full_aes_db_profile() -> TenantCryptoProfile {
        TenantCryptoProfile {
            encryption_mode: "full".into(),
            suite: Some(SUITE_AES_256_GCM.into()),
            data_alg: Some("aes-256-gcm".into()),
            mac_alg: None,
            require_signature: false,
            allow_insecure: false,
            nonce_ttl_seconds: 300,
            clock_skew_seconds: 300,
        }
    }

    #[test]
    fn parses_modes_and_rejects_unknown() {
        assert!(matches!(
            parse_transport_mode("none").unwrap(),
            TransportMode::None
        ));
        assert!(matches!(
            parse_transport_mode("request").unwrap(),
            TransportMode::Request
        ));
        assert!(matches!(
            parse_transport_mode("full").unwrap(),
            TransportMode::Full
        ));
        let err = parse_transport_mode("legacy").unwrap_err();
        assert!(err.to_string().contains("unsupported encryption_mode"));
    }

    #[test]
    fn rejects_uppercase_algorithm_alias() {
        let err = parse_optional_alg(Some("AES-256-GCM"), "data_alg").unwrap_err();
        assert!(err.to_string().contains("unsupported data_alg"));
    }

    #[test]
    fn mode_full_aes_roundtrip_via_profile_seal_open() {
        let registry = AlgorithmRegistry::global();
        let db_profile = full_aes_db_profile();
        let transport = db_profile.transport_profile().expect("transport");
        transport.validate(registry).expect("validate");
        let key = [11u8; 32];
        let tenant_id = "11111111-1111-1111-1111-111111111111";
        let keys = TransportKeyMaterial::derive(&key, tenant_id).expect("derive keys");
        let c2g_enc = keys
            .enc_key(EnvelopeDirection::ClientToGateway, AlgorithmId::Aes256Gcm)
            .expect("c2g enc key");
        let g2c_enc = keys
            .enc_key(EnvelopeDirection::GatewayToClient, AlgorithmId::Aes256Gcm)
            .expect("g2c enc key");
        let plaintext = br#"{"ok":true}"#;
        let sealed = seal_envelope_with_keys(SealEnvelopeWithKeysParams {
            profile: &transport,
            data_alg: AlgorithmId::Aes256Gcm,
            mac_alg: None,
            registry,
            enc_key: c2g_enc,
            mac_key: None,
            direction: EnvelopeDirection::ClientToGateway,
            tenant_id,
            http_path: "/api/v1/gateway",
            plaintext,
            timestamp: 1_710_000_000,
        })
        .expect("seal");
        assert_eq!(sealed.data_alg, "aes-256-gcm");
        let opened = open_envelope_with_keys(OpenEnvelopeWithKeysParams {
            profile: &transport,
            data_alg: AlgorithmId::Aes256Gcm,
            mac_alg: None,
            registry,
            enc_key: c2g_enc,
            mac_key: None,
            direction: EnvelopeDirection::ClientToGateway,
            tenant_id,
            http_path: "/api/v1/gateway",
            envelope: &sealed,
        })
        .expect("open");
        assert_eq!(opened, plaintext);
        assert!(
            open_envelope_with_keys(OpenEnvelopeWithKeysParams {
                profile: &transport,
                data_alg: AlgorithmId::Aes256Gcm,
                mac_alg: None,
                registry,
                enc_key: g2c_enc,
                mac_key: None,
                direction: EnvelopeDirection::GatewayToClient,
                tenant_id,
                http_path: "/api/v1/gateway",
                envelope: &sealed,
            })
            .is_err()
        );
    }

    #[test]
    fn mode_none_cannot_be_used_for_encrypting_profile_fields() {
        let profile = TenantCryptoProfile {
            encryption_mode: "none".into(),
            suite: None,
            data_alg: None,
            mac_alg: None,
            require_signature: false,
            allow_insecure: false,
            nonce_ttl_seconds: 300,
            clock_skew_seconds: 300,
        };
        let transport = profile.transport_profile().expect("transport");
        assert!(matches!(transport.mode, TransportMode::None));
        let registry = AlgorithmRegistry::global();
        transport.validate(registry).expect("plaintext profile ok");
    }

    #[test]
    fn legacy_denied_maps_to_forbidden() {
        let err = map_crypto_profile_error(CryptoError::LegacyNotAllowed {
            id: AlgorithmId::Aes256Ecb,
        });
        match err {
            ProxyError::Forbidden(msg) => {
                assert!(msg.contains("legacy algorithm denied"));
                assert!(msg.contains("aes-256-ecb"));
            }
            other => panic!("unexpected {other:?}"),
        }
        let err = map_transport_crypto_error(TransportCryptoError::UnsupportedAlgorithm);
        assert!(matches!(err, ProxyError::BadRequest(_)));
    }

    #[test]
    fn timestamp_and_nonce_validation_and_ttl_floor() {
        assert_eq!(super::effective_nonce_ttl_seconds(300, 300), 660);
        assert_eq!(super::effective_nonce_ttl_seconds(900, 300), 900);

        let mut env = mazbri_core::crypto::transport::TransportEnvelope {
            encrypted: true,
            data_alg: "aes-256-gcm".into(),
            mac_alg: None,
            timestamp: i64::MIN,
            nonce: "short".into(),
            iv: String::new(),
            ciphertext: String::new(),
            tag: String::new(),
            signature: String::new(),
        };
        assert!(super::validate_timestamp(&env, 300).is_err());
        assert!(super::validate_nonce(&env).is_err());
        env.nonce = "valid-nonce-12345".into();
        assert!(super::validate_nonce(&env).is_ok());
        env.nonce = "bad nonce with space".into();
        assert!(super::validate_nonce(&env).is_err());
        env.nonce = "x".repeat(129);
        assert!(super::validate_nonce(&env).is_err());
    }

    #[tokio::test]
    async fn evict_stale_crypto_caches_evicts_absent_plaintext_and_encrypted_tenants() {
        let redis = mazbri_core::redis::RedisClient::unconnected("redis://127.0.0.1:1").unwrap();
        let kr = mazbri_core::crypto::supplier_secrets::RootMaterialKeyring::from_raw_keys(
            Some("v1".into()),
            true,
            [("v1".into(), [0x55u8; 32])],
        )
        .unwrap();
        let state = super::TenantCryptoState::for_test_with_keyring(redis, kr);
        let active_plain_tenant = uuid::Uuid::new_v4();
        let stale_plain_tenant = uuid::Uuid::new_v4();
        let active_enc_tenant = uuid::Uuid::new_v4();
        let stale_enc_tenant = uuid::Uuid::new_v4();

        let plain_profile = TenantCryptoProfile {
            encryption_mode: "none".into(),
            suite: None,
            data_alg: None,
            mac_alg: None,
            require_signature: false,
            allow_insecure: false,
            nonce_ttl_seconds: 660,
            clock_skew_seconds: 300,
        };
        state
            .profile_cache
            .insert(
                active_plain_tenant,
                super::CachedTenantCryptoProfile::from_db(
                    active_plain_tenant,
                    plain_profile.clone(),
                ),
            )
            .await;
        state
            .profile_cache
            .insert(
                stale_plain_tenant,
                super::CachedTenantCryptoProfile::from_db(stale_plain_tenant, plain_profile),
            )
            .await;
        state
            .profile_cache
            .insert(
                active_enc_tenant,
                super::CachedTenantCryptoProfile::from_db(active_enc_tenant, full_aes_db_profile()),
            )
            .await;
        state
            .profile_cache
            .insert(
                stale_enc_tenant,
                super::CachedTenantCryptoProfile::from_db(stale_enc_tenant, full_aes_db_profile()),
            )
            .await;

        let active = std::collections::HashSet::from([active_plain_tenant, active_enc_tenant]);
        state.evict_stale_crypto_caches(active, std::collections::HashSet::new());
        state.profile_cache.run_pending_tasks().await;

        assert!(
            state
                .profile_cache
                .get(&active_plain_tenant)
                .await
                .is_some(),
            "active plaintext tenant must remain cached across full snapshot refreshes"
        );
        assert!(
            state.profile_cache.get(&stale_plain_tenant).await.is_none(),
            "deleted plaintext tenant absent from full snapshot must be evicted"
        );
        assert!(state.profile_cache.get(&active_enc_tenant).await.is_some());
        assert!(state.profile_cache.get(&stale_enc_tenant).await.is_none());
    }

    #[tokio::test]
    async fn key_inflight_coalesces_waiters_and_cleans_up_on_drop() {
        let redis = mazbri_core::redis::RedisClient::unconnected("redis://127.0.0.1:1").unwrap();
        let kr = mazbri_core::crypto::supplier_secrets::RootMaterialKeyring::from_raw_keys(
            Some("v1".into()),
            true,
            [("v1".into(), [0x55u8; 32])],
        )
        .unwrap();
        let state = super::TenantCryptoState::for_test_with_keyring(redis, kr);
        let tenant_id = uuid::Uuid::new_v4();
        let (tx, rx) = tokio::sync::watch::channel(None);
        {
            let mut map = state.key_inflight.lock().unwrap();
            map.insert(
                tenant_id,
                super::InflightSlot {
                    slot_id: 99,
                    rx: rx.clone(),
                },
            );
        }
        let guard = super::InflightCleanupGuard {
            inflight: std::sync::Arc::clone(&state.key_inflight),
            tenant_id,
            slot_id: 99,
            tx,
            on_cancel: || super::KeyLookupError::Unavailable("cancelled".to_string()),
            sent: false,
        };
        let mut rx1 = state.spawn_key_singleflight(tenant_id);
        let mut rx2 = state.spawn_key_singleflight(tenant_id);
        assert_eq!(state.key_inflight.lock().unwrap().len(), 1);
        drop(guard);
        assert!(state.key_inflight.lock().unwrap().is_empty());
        assert!(matches!(
            rx1.wait_for(Option::is_some).await.unwrap().as_ref(),
            Some(Err(super::KeyLookupError::Unavailable(_)))
        ));
        assert!(matches!(
            rx2.wait_for(Option::is_some).await.unwrap().as_ref(),
            Some(Err(super::KeyLookupError::Unavailable(_)))
        ));
    }

    #[tokio::test]
    async fn callback_secret_decryption_verifies_aad_and_classifies_transient_refresh_errors() {
        use mazbri_callback::{
            CALLBACK_SECRET_AAD_FIELD_NAME, CALLBACK_SECRET_AAD_OWNER_KIND, SecretResolveError,
        };
        use mazbri_core::crypto::supplier_secrets::{
            RootMaterialKeyring, encrypt_secret_with_alg_and_aad,
        };

        let redis = mazbri_core::redis::RedisClient::unconnected("redis://127.0.0.1:1").unwrap();
        let kr_v1 = RootMaterialKeyring::from_raw_keys(
            Some("v1".into()),
            true,
            [("v1".into(), [0x33u8; 32])],
        )
        .unwrap();
        let kr_v2 = RootMaterialKeyring::from_raw_keys(
            Some("v2".into()),
            true,
            [("v2".into(), [0x44u8; 32])],
        )
        .unwrap();

        let sub_id = uuid::Uuid::now_v7();
        let other_sub_id = uuid::Uuid::now_v7();
        let long_secret = "s".repeat(200);
        let encrypted_v1 = encrypt_secret_with_alg_and_aad(
            &long_secret,
            &kr_v1,
            AlgorithmId::Aes256Gcm,
            CALLBACK_SECRET_AAD_OWNER_KIND,
            &sub_id.to_string(),
            CALLBACK_SECRET_AAD_FIELD_NAME,
        )
        .expect("encrypt v1");
        assert!(
            encrypted_v1.len() > 255,
            "200-byte secret enc:v3 exceeds VARCHAR(255)"
        );

        let state = super::TenantCryptoState::for_test_with_keyring(redis, kr_v1);
        let decrypted = state
            .decrypt_callback_secret(sub_id, &encrypted_v1)
            .await
            .expect("decrypt matching AAD");
        assert_eq!(decrypted, long_secret);

        let wrong_aad = state
            .decrypt_callback_secret(other_sub_id, &encrypted_v1)
            .await
            .expect_err("wrong subscription_id must fail AAD");
        assert!(matches!(wrong_aad, SecretResolveError::Permanent(_)));

        // Unencrypted plaintext secret is rejected cleanly (enc:v3 mandatory).
        let plain_err = state
            .decrypt_callback_secret(sub_id, "legacy-plain-secret")
            .await
            .expect_err("plaintext callback secret must be rejected");
        assert!(matches!(plain_err, SecretResolveError::Permanent(_)));

        // Unknown key_version triggers refresh; unreachable cert-service yields Transient (retriable), NOT Permanent.
        let encrypted_v2 = encrypt_secret_with_alg_and_aad(
            &long_secret,
            &kr_v2,
            AlgorithmId::Aes256Gcm,
            CALLBACK_SECRET_AAD_OWNER_KIND,
            &sub_id.to_string(),
            CALLBACK_SECRET_AAD_FIELD_NAME,
        )
        .expect("encrypt v2");
        let transient_err = state
            .decrypt_callback_secret(sub_id, &encrypted_v2)
            .await
            .expect_err("missing key_version with unreachable cert-service must be Transient");
        assert!(matches!(transient_err, SecretResolveError::Transient(_)));
    }

    #[tokio::test]
    async fn cached_profile_preserves_error_mapping_and_encrypt_reuses_request_key_material() {
        let tenant_id = uuid::Uuid::new_v4();
        let legacy_denied = TenantCryptoProfile {
            encryption_mode: "full".into(),
            suite: None,
            data_alg: Some("aes-256-ecb".into()),
            mac_alg: Some("hmac-sha256".into()),
            require_signature: true,
            allow_insecure: false,
            nonce_ttl_seconds: 300,
            clock_skew_seconds: 300,
        };
        let cached_legacy = super::CachedTenantCryptoProfile::from_db(tenant_id, legacy_denied);
        assert!(matches!(
            cached_legacy.parsed_transport().unwrap_err(),
            ProxyError::Forbidden(_)
        ));

        let bad_alg = TenantCryptoProfile {
            encryption_mode: "full".into(),
            suite: None,
            data_alg: Some("AES-256-GCM".into()),
            mac_alg: None,
            require_signature: false,
            allow_insecure: false,
            nonce_ttl_seconds: 300,
            clock_skew_seconds: 300,
        };
        let cached_bad = super::CachedTenantCryptoProfile::from_db(tenant_id, bad_alg);
        assert!(matches!(
            cached_bad.parsed_transport().unwrap_err(),
            ProxyError::BadRequest(_)
        ));

        // Verify encrypt_response_bytes reuses passed CachedTenantKeyMaterial without touching key_cache/DB.
        let redis = mazbri_core::redis::RedisClient::unconnected("redis://127.0.0.1:1").unwrap();
        let kr = mazbri_core::crypto::supplier_secrets::RootMaterialKeyring::from_raw_keys(
            Some("v1".into()),
            true,
            [("v1".into(), [0x55u8; 32])],
        )
        .unwrap();
        let state = super::TenantCryptoState::for_test_with_keyring(redis, kr);
        let cached_profile =
            super::CachedTenantCryptoProfile::from_db(tenant_id, full_aes_db_profile());
        let raw_key = [0x42u8; 32];
        let material = std::sync::Arc::new(super::CachedTenantKeyMaterial::new(
            &cached_profile.tenant_id_str,
            &raw_key,
        ));

        let sealed = state
            .encrypt_response_bytes(
                tenant_id,
                &cached_profile,
                Some(&material),
                br#"{"reused":true}"#,
                "/api/v1/gateway",
            )
            .await
            .expect("encrypt reusing in-request key material");
        let transport = cached_profile.raw.transport_profile().unwrap();
        let keys = TransportKeyMaterial::derive(&raw_key, &cached_profile.tenant_id_str)
            .expect("derive keys");
        let g2c_enc = keys
            .enc_key(EnvelopeDirection::GatewayToClient, AlgorithmId::Aes256Gcm)
            .expect("g2c enc key");
        let opened = open_envelope_with_keys(OpenEnvelopeWithKeysParams {
            profile: &transport,
            data_alg: AlgorithmId::Aes256Gcm,
            mac_alg: None,
            registry: AlgorithmRegistry::global(),
            enc_key: g2c_enc,
            mac_key: None,
            direction: EnvelopeDirection::GatewayToClient,
            tenant_id: &cached_profile.tenant_id_str,
            http_path: "/api/v1/gateway",
            envelope: &sealed,
        })
        .expect("decrypt sealed response");
        assert_eq!(opened, br#"{"reused":true}"#);
    }
}
