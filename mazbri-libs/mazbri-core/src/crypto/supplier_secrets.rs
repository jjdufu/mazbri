//! 供应商 `auth_flow.credentials` 与上游 mTLS 私钥落库加密（`enc:v3:` 单一格式）。
//!
//! - 唯一密文格式：`enc:v3:<key_version>:<kebab-alg>:<base64(nonce ‖ ciphertext ‖ tag)>`
//! - 密钥来源：统一收敛至 `cert-service` 下发的商业根材料多版本密钥环 [`RootMaterialKeyring`]
//!   （彻底移除硬编码弱种子与独立环境变量密钥）
//! - 密钥派生：`HKDF-SHA256(ikm = master_key[key_version], salt = key_version, info = "mazbri-supplier-secrets-v3")`
//! - 规范化 AAD：`supplier_secret|{owner_kind}|{owner_id}|{field_name}|{alg}`

use super::tenant_key::{
    RootProtectionKeyring, decode_configured_key, fetch_root_protection_keyring,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use hkdf::Hkdf;
use hmac::digest::KeyInit;
use hmac::{Hmac, Mac};
use mazbri_crypto::aead::{AEAD_NONCE_LEN, AEAD_TAG_LEN};
use mazbri_crypto::id::AlgorithmId;
use mazbri_crypto::material::{KeyPurpose, KeyRef};
use mazbri_crypto::parse_algorithm_id;
use mazbri_crypto::registry::AlgorithmRegistry;
use mazbri_crypto::traits::AeadSeal;
use parking_lot::RwLock;
use rand::Rng;
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::Arc;
use subtle::ConstantTimeEq;
use thiserror::Error;
use zeroize::Zeroizing;

/// 落库密文唯一前缀（其后为 `<key_version>:<alg>:<b64>`）。
pub const ENCRYPTED_PREFIX: &str = "enc:v3:";

/// 默认落库 AEAD。
pub const DEFAULT_SECRET_ALGORITHM: &str = "aes-256-gcm";

/// 供应商凭据落库派生域标签（与租户传输层、配置中心、MFA 正交隔离）。
pub const SUPPLIER_SECRETS_HKDF_INFO: &[u8] = b"mazbri-supplier-secrets-v3";

/// 租户 API Key HMAC-SHA256 Pepper 派生域标签（与供应商密钥、共享存储完全隔离）。
pub const API_KEY_PEPPER_HKDF_INFO: &[u8] = b"mazbri-api-key-pepper-v1";

/// 租户 API Key HMAC-SHA256 校验串前缀（格式：`$hmac-sha256$<key_version>$<64-hex>`）。
pub const API_KEY_HMAC_PREFIX: &str = "$hmac-sha256$";

/// 网关出进程共享存储（响应缓存 / 幂等 / 熔断降级快照）HKDF 盐值。
pub const SHARED_STORE_HKDF_SALT: &[u8] = b"mazbri-gw-shared-store-v1";

/// 供应商级凭据归属类型（`suppliers.config`）。
pub const SECRET_OWNER_KIND_SUPPLIER: &str = "supplier";

/// 渠道级凭据归属类型（`channels.config.egress`）。
pub const SECRET_OWNER_KIND_CHANNEL: &str = "channel";

/// 草稿箱凭据归属类型（`connector_drafts`）。
pub const SECRET_OWNER_KIND_DRAFT: &str = "draft";

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SupplierSecretsError {
    #[error("{0}")]
    Message(String),
}

impl SupplierSecretsError {
    #[must_use]
    pub fn msg(s: impl Into<String>) -> Self {
        Self::Message(s.into())
    }
}

/// 内存态多版本商业根保护密钥环（析构时自动清零全部主密钥与完整性密钥）。
#[derive(Clone)]
pub struct RootMaterialKeyring {
    current_key_version: Option<String>,
    issuance_allowed: bool,
    master_keys: HashMap<String, Zeroizing<[u8; 32]>>,
    integrity_keys: HashMap<String, Zeroizing<[u8; 32]>>,
    api_key_peppers: HashMap<String, Zeroizing<[u8; 32]>>,
    dummy_api_key_pepper: Zeroizing<[u8; 32]>,
}

impl std::fmt::Debug for RootMaterialKeyring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut versions: Vec<&str> = self.master_keys.keys().map(String::as_str).collect();
        versions.sort_unstable();
        f.debug_struct("RootMaterialKeyring")
            .field("current_key_version", &self.current_key_version)
            .field("issuance_allowed", &self.issuance_allowed)
            .field("versions", &versions)
            .finish_non_exhaustive()
    }
}

impl RootMaterialKeyring {
    /// 从 `GET /authorizations/root/materials/keyring` 响应构造密钥环。
    ///
    /// # Errors
    ///
    /// 材料为空、版本号非法或密钥字节长度不是 32 字节时返回错误。
    pub fn from_protection_keyring(
        keyring: &RootProtectionKeyring,
    ) -> Result<Self, SupplierSecretsError> {
        if keyring.materials.is_empty() {
            return Err(SupplierSecretsError::msg(
                "root material keyring contains no key versions",
            ));
        }
        let mut master_keys = HashMap::with_capacity(keyring.materials.len());
        let mut integrity_keys = HashMap::with_capacity(keyring.materials.len());
        for item in &keyring.materials {
            validate_key_version(&item.current_key_version)?;
            let m_vec = Zeroizing::new(
                decode_configured_key(&item.master_key)
                    .map_err(|e| SupplierSecretsError::msg(format!("invalid master_key: {e}")))?,
            );
            let i_vec =
                Zeroizing::new(decode_configured_key(&item.integrity_key).map_err(|e| {
                    SupplierSecretsError::msg(format!("invalid integrity_key: {e}"))
                })?);
            let mut m_arr = Zeroizing::new([0u8; 32]);
            m_arr.copy_from_slice(&m_vec);
            let mut i_arr = Zeroizing::new([0u8; 32]);
            i_arr.copy_from_slice(&i_vec);
            master_keys.insert(item.current_key_version.clone(), m_arr);
            integrity_keys.insert(item.current_key_version.clone(), i_arr);
        }
        let current = if keyring.issuance_allowed {
            keyring.current_key_version.clone()
        } else {
            None
        };
        if let Some(ref cur) = current
            && !master_keys.contains_key(cur)
        {
            return Err(SupplierSecretsError::msg(format!(
                "current_key_version '{cur}' missing from keyring materials"
            )));
        }
        let (api_key_peppers, dummy_api_key_pepper) =
            build_api_key_peppers(&master_keys, current.as_deref())?;
        Ok(Self {
            current_key_version: current,
            issuance_allowed: keyring.issuance_allowed,
            master_keys,
            integrity_keys,
            api_key_peppers,
            dummy_api_key_pepper,
        })
    }

    /// 从原始 32 字节主密钥表构造密钥环（供本地工具与单元测试显式注入）。
    ///
    /// # Errors
    ///
    /// 密钥表为空、版本号含冒号或 `current_key_version` 未包含在表中时返回错误。
    pub fn from_raw_keys<I>(
        current_key_version: Option<String>,
        issuance_allowed: bool,
        entries: I,
    ) -> Result<Self, SupplierSecretsError>
    where
        I: IntoIterator<Item = (String, [u8; 32])>,
    {
        let mut master_keys = HashMap::new();
        for (ver, raw) in entries {
            validate_key_version(&ver)?;
            master_keys.insert(ver, Zeroizing::new(raw));
        }
        if master_keys.is_empty() {
            return Err(SupplierSecretsError::msg("keyring entries cannot be empty"));
        }
        let effective_current = if issuance_allowed {
            current_key_version
        } else {
            None
        };
        if let Some(ref cur) = effective_current
            && !master_keys.contains_key(cur)
        {
            return Err(SupplierSecretsError::msg(format!(
                "current_key_version '{cur}' missing from raw keyring"
            )));
        }
        let (api_key_peppers, dummy_api_key_pepper) =
            build_api_key_peppers(&master_keys, effective_current.as_deref())?;
        Ok(Self {
            current_key_version: effective_current,
            issuance_allowed,
            master_keys,
            integrity_keys: HashMap::new(),
            api_key_peppers,
            dummy_api_key_pepper,
        })
    }

    #[must_use]
    pub fn current_key_version(&self) -> Option<&str> {
        self.current_key_version.as_deref()
    }

    #[must_use]
    pub const fn issuance_allowed(&self) -> bool {
        self.issuance_allowed
    }

    #[must_use]
    pub fn master_key_for_version(&self, version: &str) -> Option<&[u8; 32]> {
        self.master_keys.get(version).map(|z| &**z)
    }

    #[must_use]
    pub fn integrity_key_for_version(&self, version: &str) -> Option<&[u8; 32]> {
        self.integrity_keys.get(version).map(|z| &**z)
    }

    #[must_use]
    pub fn has_key_version(&self, version: &str) -> bool {
        self.master_keys.contains_key(version)
    }

    #[must_use]
    pub fn versions(&self) -> Vec<&str> {
        let mut out: Vec<&str> = self.master_keys.keys().map(String::as_str).collect();
        out.sort_unstable();
        out
    }

    /// 选取用于网关共享存储（响应缓存 / 幂等 / 熔断降级快照）密封的密钥版本：
    /// 优先取 `current_key_version()`；许可证宽限期返回 `None` 时回退取字典序最新可用版本。
    ///
    /// # Errors
    ///
    /// 密钥环中没有任何可用主密钥版本时返回错误。
    pub fn seal_version_for_shared_store(&self) -> Result<(&str, &[u8; 32]), SupplierSecretsError> {
        if let Some(cur) = self.current_key_version.as_deref()
            && let Some(master) = self.master_key_for_version(cur)
        {
            return Ok((cur, master));
        }
        let latest = self.versions().into_iter().next_back().ok_or_else(|| {
            SupplierSecretsError::msg(
                "no available root material key_version for shared store sealing",
            )
        })?;
        let master = self.master_key_for_version(latest).ok_or_else(|| {
            SupplierSecretsError::msg(format!("root material version '{latest}' not loaded"))
        })?;
        Ok((latest, master))
    }

    /// 使用商业根材料密钥环按 `(domain, tenant_id)` 派生按租户 AES-256-GCM 密钥密封共享存储载荷。
    /// 返回 `(key_version, nonce || ciphertext || tag)`。
    ///
    /// # Errors
    ///
    /// 密钥环无可用版本、HKDF 派生或 AEAD 密封失败时返回错误。
    pub fn seal_shared_store(
        &self,
        domain: &str,
        tenant_id: &str,
        storage_key: &str,
        plaintext: &[u8],
    ) -> Result<(String, Vec<u8>), SupplierSecretsError> {
        let (key_version, master_key) = self.seal_version_for_shared_store()?;
        let derived = derive_shared_store_key(master_key, domain, tenant_id)?;
        let (_, sealer) = resolve_aead(AlgorithmRegistry::global(), DEFAULT_SECRET_ALGORITHM)?;
        let key_ref = KeyRef::raw(KeyPurpose::KeyWrap, derived.to_vec());
        let mut nonce = [0u8; AEAD_NONCE_LEN];
        rand::rng().fill_bytes(&mut nonce);
        let aad = build_shared_store_aad(domain, tenant_id, storage_key);
        let packed = sealer
            .seal(&key_ref, &nonce, aad.as_bytes(), plaintext)
            .map_err(|e| SupplierSecretsError::msg(format!("seal shared store failed: {e}")))?;
        if packed.len() < AEAD_TAG_LEN {
            return Err(SupplierSecretsError::msg(
                "seal shared store produced short ciphertext",
            ));
        }
        let mut blob = Vec::with_capacity(AEAD_NONCE_LEN + packed.len());
        blob.extend_from_slice(&nonce);
        blob.extend_from_slice(&packed);
        Ok((key_version.to_string(), blob))
    }

    /// 按 `key_version`、`domain`、`tenant_id` 与 `storage_key` 解封网关共享存储载荷。
    ///
    /// # Errors
    ///
    /// `key_version` 不存在、密文过短、AAD 不匹配或认证标签校验失败时返回错误。
    pub fn open_shared_store(
        &self,
        key_version: &str,
        domain: &str,
        tenant_id: &str,
        storage_key: &str,
        blob: &[u8],
    ) -> Result<Vec<u8>, SupplierSecretsError> {
        let master_key = self.master_key_for_version(key_version).ok_or_else(|| {
            SupplierSecretsError::msg(format!(
                "root material key_version '{key_version}' not found in keyring"
            ))
        })?;
        if blob.len() < AEAD_NONCE_LEN + AEAD_TAG_LEN {
            return Err(SupplierSecretsError::msg(
                "shared store ciphertext too short",
            ));
        }
        let derived = derive_shared_store_key(master_key, domain, tenant_id)?;
        let (_, opener) = resolve_aead(AlgorithmRegistry::global(), DEFAULT_SECRET_ALGORITHM)?;
        let key_ref = KeyRef::raw(KeyPurpose::KeyWrap, derived.to_vec());
        let (nonce, ct) = blob.split_at(AEAD_NONCE_LEN);
        let aad = build_shared_store_aad(domain, tenant_id, storage_key);
        opener
            .open(&key_ref, nonce, aad.as_bytes(), ct)
            .map_err(|_| {
                SupplierSecretsError::msg(
                    "open shared store failed (wrong key_version, AAD mismatch, or tampered ciphertext)",
                )
            })
    }

    /// 使用当前可签发根密钥版本派生独立 Pepper，为高熵随机 API Key secret 生成
    /// `$hmac-sha256$<key_version>$<64-hex>` 校验串。
    ///
    /// # Errors
    ///
    /// 许可证禁止新签发（含宽限期）、缺少当前版本或派生失败时返回错误。
    pub fn hash_api_key_secret(&self, secret: &[u8]) -> Result<String, SupplierSecretsError> {
        let (key_version, _) = self.require_encryption_version()?;
        if key_version.contains('$') {
            return Err(SupplierSecretsError::msg(format!(
                "root material key_version '{key_version}' cannot contain '$'"
            )));
        }
        let pepper = self.api_key_peppers.get(key_version).ok_or_else(|| {
            SupplierSecretsError::msg(format!(
                "root material key_version '{key_version}' not found in keyring"
            ))
        })?;
        let mac = compute_api_key_hmac(pepper, secret)?;
        Ok(format!(
            "{API_KEY_HMAC_PREFIX}{key_version}${}",
            hex::encode(mac)
        ))
    }

    /// 使用预解析的 `(key_version, expected_mac)` 与预派生 Pepper 执行常量时间 HMAC-SHA256 校验（零堆分配）。
    ///
    /// # Errors
    ///
    /// `key_version` 未装载或 HMAC 初始化失败时返回错误。
    pub fn verify_parsed_api_key_mac(
        &self,
        secret: &[u8],
        key_version: &str,
        expected_mac: &[u8; 32],
    ) -> Result<bool, SupplierSecretsError> {
        let pepper = self.api_key_peppers.get(key_version).ok_or_else(|| {
            SupplierSecretsError::msg(format!(
                "root material key_version '{key_version}' not found in keyring"
            ))
        })?;
        let computed = compute_api_key_hmac(pepper, secret)?;
        Ok(bool::from(computed.ct_eq(expected_mac)))
    }

    /// 校验 API Key secret 与 `$hmac-sha256$<key_version>$<64-hex>` 校验串是否一致（常量时间比对）。
    /// 支持历史根密钥版本与宽限期读取校验。
    ///
    /// # Errors
    ///
    /// 校验串格式非法、对应 `key_version` 未装载或派生失败时返回错误。
    pub fn verify_api_key_secret(
        &self,
        secret: &[u8],
        stored_hash: &str,
    ) -> Result<bool, SupplierSecretsError> {
        let (key_version, expected) = parse_hmac_api_key_hash(stored_hash)?;
        self.verify_parsed_api_key_mac(secret, key_version, &expected)
    }

    fn require_encryption_version(&self) -> Result<(&str, &[u8; 32]), SupplierSecretsError> {
        if !self.issuance_allowed {
            return Err(SupplierSecretsError::msg(
                "commercial root material issuance/encryption is currently disallowed by license state",
            ));
        }
        let ver = self.current_key_version.as_deref().ok_or_else(|| {
            SupplierSecretsError::msg(
                "no active current_key_version available for encrypting new secrets",
            )
        })?;
        let master = self.master_key_for_version(ver).ok_or_else(|| {
            SupplierSecretsError::msg(format!("active root material version '{ver}' not loaded"))
        })?;
        Ok((ver, master))
    }
}

/// 统一密钥环借用或持有包装。
#[derive(Debug)]
pub enum KeyringBorrow<'a> {
    /// 引用借用。
    Borrowed(&'a RootMaterialKeyring),
    /// 共享引用计数持有。
    Shared(Arc<RootMaterialKeyring>),
    /// 按值持有。
    Owned(RootMaterialKeyring),
}

impl std::ops::Deref for KeyringBorrow<'_> {
    type Target = RootMaterialKeyring;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(r) => r,
            Self::Shared(a) => a.as_ref(),
            Self::Owned(o) => o,
        }
    }
}

/// 统一借用特质，兼容 `&RootMaterialKeyring`、`Arc<RootMaterialKeyring>` 与 `&Arc<RootMaterialKeyring>`。
pub trait KeyringRef<'a> {
    /// 消费入参并转换为统一密钥环借用包装。
    fn into_keyring(self) -> KeyringBorrow<'a>;
}

impl KeyringRef<'static> for RootMaterialKeyring {
    fn into_keyring(self) -> KeyringBorrow<'static> {
        KeyringBorrow::Owned(self)
    }
}

impl<'a> KeyringRef<'a> for &'a RootMaterialKeyring {
    fn into_keyring(self) -> KeyringBorrow<'a> {
        KeyringBorrow::Borrowed(self)
    }
}

impl KeyringRef<'static> for Arc<RootMaterialKeyring> {
    fn into_keyring(self) -> KeyringBorrow<'static> {
        KeyringBorrow::Shared(self)
    }
}

impl<'a> KeyringRef<'a> for &'a Arc<RootMaterialKeyring> {
    fn into_keyring(self) -> KeyringBorrow<'a> {
        KeyringBorrow::Borrowed(self.as_ref())
    }
}

static GLOBAL_KEYRING: RwLock<Option<Arc<RootMaterialKeyring>>> = RwLock::new(None);

/// 原子更新当前进程共享的商业根材料密钥环。
pub fn install_root_material_keyring(keyring: RootMaterialKeyring) -> Arc<RootMaterialKeyring> {
    let arc = Arc::new(keyring);
    *GLOBAL_KEYRING.write() = Some(Arc::clone(&arc));
    arc
}

/// 清空进程级根材料密钥环。
pub fn clear_root_material_keyring() {
    *GLOBAL_KEYRING.write() = None;
}

/// 获取当前进程已装载的根材料密钥环；未装载时直接拒绝（无任何硬编码种子或环境变量回退）。
///
/// # Errors
///
/// 进程尚未从 `cert-service` 同步根材料密钥环时返回错误。
pub fn supplier_secrets_key() -> Result<Arc<RootMaterialKeyring>, SupplierSecretsError> {
    GLOBAL_KEYRING.read().clone().ok_or_else(|| {
        SupplierSecretsError::msg(
            "commercial root material keyring is not initialized; sync from cert-service /authorizations/root/materials/keyring first",
        )
    })
}

/// 判断落库 `credential_secret_hash` 是否为 `$hmac-sha256$` 校验串。
#[must_use]
pub fn is_hmac_api_key_hash(stored_hash: &str) -> bool {
    stored_hash.starts_with(API_KEY_HMAC_PREFIX)
}

/// 解析 `$hmac-sha256$<key_version>$<64-hex>` 校验串为 `(key_version, expected_mac)`。
///
/// # Errors
///
/// 前缀缺失、分段异常、`key_version` 非法或 64 字节 hex 解码失败时返回错误。
pub fn parse_hmac_api_key_hash(
    stored_hash: &str,
) -> Result<(&str, [u8; 32]), SupplierSecretsError> {
    let Some(rest) = stored_hash.strip_prefix(API_KEY_HMAC_PREFIX) else {
        return Err(SupplierSecretsError::msg(
            "stored API key hash missing $hmac-sha256$ prefix",
        ));
    };
    let mut parts = rest.split('$');
    let (Some(key_version), Some(expected_hex), None) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(SupplierSecretsError::msg(
            "malformed $hmac-sha256$ API key hash format",
        ));
    };
    validate_key_version(key_version)?;
    if expected_hex.len() != 64 {
        return Err(SupplierSecretsError::msg(
            "invalid $hmac-sha256$ digest length",
        ));
    }
    let mut expected = [0u8; 32];
    hex::decode_to_slice(expected_hex, &mut expected)
        .map_err(|_| SupplierSecretsError::msg("invalid hex in $hmac-sha256$ API key hash"))?;
    Ok((key_version, expected))
}

/// 未知前缀或非法格式时执行一次等价开销的哑 HMAC-SHA256 校验（不依赖 Argon2，消除 `DoS` 放大面）。
pub fn dummy_hmac_api_key_verify(secret: &[u8]) {
    let pepper = {
        let guard = GLOBAL_KEYRING.read();
        guard.as_ref().map_or_else(
            || Zeroizing::new([0u8; 32]),
            |kr| Zeroizing::new(*kr.dummy_api_key_pepper),
        )
    };
    if let Ok(computed) = compute_api_key_hmac(&pepper, secret) {
        let _ = computed.ct_eq(&[0u8; 32]);
    }
}

/// 同步拉取并装载商业根保护密钥环，并启动每 60 秒后台定时刷新任务。
///
/// # Errors
///
/// HTTP 客户端构建、向 `cert-service` 拉取或解码根密钥环失败时返回错误。
pub async fn warm_and_spawn_root_material_keyring(
    cert_service_url: &str,
    cert_service_token: &str,
    service_label: &str,
) -> Result<Arc<RootMaterialKeyring>, SupplierSecretsError> {
    let cert_client = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| SupplierSecretsError::msg(format!("build cert HTTP client failed: {e}")))?;
    let keyring =
        refresh_root_material_keyring(&cert_client, cert_service_url, cert_service_token).await?;
    tracing::info!(
        service = service_label,
        versions = ?keyring.versions(),
        issuance_allowed = keyring.issuance_allowed(),
        "Pre-warmed multi-version commercial root material keyring"
    );
    let url = cert_service_url.to_string();
    let token = cert_service_token.to_string();
    let label = service_label.to_string();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        interval.tick().await;
        loop {
            interval.tick().await;
            if let Err(err) = refresh_root_material_keyring(&cert_client, &url, &token).await {
                tracing::warn!(
                    service = %label,
                    error = %err,
                    "Periodic root material keyring refresh failed"
                );
            }
        }
    });
    Ok(keyring)
}

async fn refresh_root_material_keyring(
    cert_client: &reqwest::Client,
    cert_url: &str,
    cert_token: &str,
) -> Result<Arc<RootMaterialKeyring>, SupplierSecretsError> {
    let protection = fetch_root_protection_keyring(cert_client, cert_url, cert_token)
        .await
        .map_err(|e| {
            SupplierSecretsError::msg(format!("fetch root protection keyring failed: {e}"))
        })?;
    let keyring = RootMaterialKeyring::from_protection_keyring(&protection).map_err(|e| {
        SupplierSecretsError::msg(format!("decode root material keyring failed: {e}"))
    })?;
    Ok(install_root_material_keyring(keyring))
}

fn validate_key_version(version: &str) -> Result<(), SupplierSecretsError> {
    let trimmed = version.trim();
    if trimmed.is_empty() || trimmed.len() > 32 || trimmed.contains(':') {
        return Err(SupplierSecretsError::msg(format!(
            "invalid root material key_version '{version}'"
        )));
    }
    Ok(())
}

fn derive_secret_key(
    master_key: &[u8; 32],
    key_version: &str,
) -> Result<Zeroizing<[u8; 32]>, SupplierSecretsError> {
    let hkdf = Hkdf::<Sha256>::new(Some(key_version.as_bytes()), master_key);
    let mut subkey = Zeroizing::new([0u8; 32]);
    hkdf.expand(SUPPLIER_SECRETS_HKDF_INFO, &mut *subkey)
        .map_err(|e| SupplierSecretsError::msg(format!("HKDF expand failed: {e}")))?;
    Ok(subkey)
}

type KeyMaterialMap = HashMap<String, Zeroizing<[u8; 32]>>;

fn build_api_key_peppers(
    master_keys: &KeyMaterialMap,
    current_key_version: Option<&str>,
) -> Result<(KeyMaterialMap, Zeroizing<[u8; 32]>), SupplierSecretsError> {
    let mut api_key_peppers = HashMap::with_capacity(master_keys.len());
    for (ver, master) in master_keys {
        api_key_peppers.insert(ver.clone(), derive_api_key_pepper(master, ver)?);
    }
    let dummy_ver = current_key_version
        .filter(|cur| api_key_peppers.contains_key(*cur))
        .or_else(|| master_keys.keys().max().map(String::as_str))
        .ok_or_else(|| {
            SupplierSecretsError::msg("no available root material key_version for API key pepper")
        })?;
    let dummy_api_key_pepper = Zeroizing::new(*api_key_peppers[dummy_ver]);
    Ok((api_key_peppers, dummy_api_key_pepper))
}

fn derive_api_key_pepper(
    master_key: &[u8; 32],
    key_version: &str,
) -> Result<Zeroizing<[u8; 32]>, SupplierSecretsError> {
    let hkdf = Hkdf::<Sha256>::new(Some(key_version.as_bytes()), master_key);
    let mut pepper = Zeroizing::new([0u8; 32]);
    hkdf.expand(API_KEY_PEPPER_HKDF_INFO, &mut *pepper)
        .map_err(|e| {
            SupplierSecretsError::msg(format!("API key pepper HKDF expand failed: {e}"))
        })?;
    Ok(pepper)
}

fn compute_api_key_hmac(
    pepper: &[u8; 32],
    secret: &[u8],
) -> Result<[u8; 32], SupplierSecretsError> {
    let mut mac = Hmac::<Sha256>::new_from_slice(pepper)
        .map_err(|e| SupplierSecretsError::msg(format!("HMAC init failed: {e}")))?;
    mac.update(secret);
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

fn derive_shared_store_key(
    master_key: &[u8; 32],
    domain: &str,
    tenant_id: &str,
) -> Result<Zeroizing<[u8; 32]>, SupplierSecretsError> {
    let hkdf = Hkdf::<Sha256>::new(Some(SHARED_STORE_HKDF_SALT), master_key);
    let info = format!("{domain}:{tenant_id}");
    let mut subkey = Zeroizing::new([0u8; 32]);
    hkdf.expand(info.as_bytes(), &mut *subkey)
        .map_err(|e| SupplierSecretsError::msg(format!("HKDF expand failed: {e}")))?;
    Ok(subkey)
}

fn build_shared_store_aad(domain: &str, tenant_id: &str, storage_key: &str) -> String {
    format!("{domain}:{tenant_id}:{storage_key}")
}

/// 构造 `enc:v3:` 规范化 AAD：`supplier_secret|{owner_kind}|{owner_id}|{field_name}|{alg}`。
#[must_use]
pub fn build_supplier_secret_aad(
    owner_kind: &str,
    owner_id: &str,
    field_name: &str,
    alg: &str,
) -> String {
    format!("supplier_secret|{owner_kind}|{owner_id}|{field_name}|{alg}")
}

#[must_use]
pub fn is_encrypted_secret(value: &str) -> bool {
    value.starts_with(ENCRYPTED_PREFIX)
}

fn reject_legacy_at_rest_prefix(value: &str) -> Result<(), SupplierSecretsError> {
    if value.starts_with("enc:") && !is_encrypted_secret(value) {
        return Err(SupplierSecretsError::msg(
            "unsupported legacy at-rest secret format; expected enc:v3:<key_ver>:<alg>:<b64>",
        ));
    }
    Ok(())
}

fn resolve_aead(
    registry: &AlgorithmRegistry,
    alg_raw: &str,
) -> Result<(AlgorithmId, mazbri_crypto::AeadAlgorithm), SupplierSecretsError> {
    let id = parse_algorithm_id(alg_raw).map_err(|_| {
        SupplierSecretsError::msg(format!("unsupported supplier-secret algorithm: {alg_raw}"))
    })?;
    let aead = registry.aead(id).map_err(|_| {
        SupplierSecretsError::msg(format!("algorithm is not a registered AEAD: {alg_raw}"))
    })?;
    Ok((id, aead))
}

fn validate_aad_scope(
    owner_kind: &str,
    owner_id: &str,
    field_name: &str,
) -> Result<(), SupplierSecretsError> {
    if owner_kind.trim().is_empty() || owner_id.trim().is_empty() || field_name.trim().is_empty() {
        return Err(SupplierSecretsError::msg(
            "secret AAD owner_kind, owner_id, and field_name must not be empty",
        ));
    }
    Ok(())
}

/// 使用显式归属上下文 `(owner_kind, owner_id, field_name)` 密封明文凭据（默认 `aes-256-gcm`）。
///
/// # Errors
///
/// 归属上下文为空、许可证禁止新加密、算法非法、遇到旧前缀或 AEAD 密封失败时返回错误。
pub fn encrypt_secret_with_aad<'a>(
    plaintext: &str,
    keyring: impl KeyringRef<'a>,
    owner_kind: &str,
    owner_id: &str,
    field_name: &str,
) -> Result<String, SupplierSecretsError> {
    encrypt_secret_with_alg_and_aad(
        plaintext,
        keyring,
        AlgorithmId::Aes256Gcm,
        owner_kind,
        owner_id,
        field_name,
    )
}

/// 指定 AEAD 算法与归属上下文密封明文凭据，输出 `enc:v3:<key_ver>:<alg>:<b64>`。
///
/// # Errors
///
/// 归属上下文为空、许可证禁止新加密、算法非法、遇到旧前缀或 AEAD 密封失败时返回错误。
pub fn encrypt_secret_with_alg_and_aad<'a>(
    plaintext: &str,
    keyring: impl KeyringRef<'a>,
    alg: AlgorithmId,
    owner_kind: &str,
    owner_id: &str,
    field_name: &str,
) -> Result<String, SupplierSecretsError> {
    validate_aad_scope(owner_kind, owner_id, field_name)?;
    if is_encrypted_secret(plaintext) {
        return Ok(plaintext.to_string());
    }
    reject_legacy_at_rest_prefix(plaintext)?;

    let kr = keyring.into_keyring();
    let (key_version, master_key) = kr.require_encryption_version()?;
    let (_, sealer) = resolve_aead(AlgorithmRegistry::global(), alg.as_str())?;
    let derived = derive_secret_key(master_key, key_version)?;
    let key_ref = KeyRef::raw(KeyPurpose::KeyWrap, derived.to_vec());
    let mut nonce = [0u8; AEAD_NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce);
    let aad = build_supplier_secret_aad(owner_kind, owner_id, field_name, alg.as_str());
    let packed = sealer
        .seal(&key_ref, &nonce, aad.as_bytes(), plaintext.as_bytes())
        .map_err(|e| SupplierSecretsError::msg(format!("encrypt credential failed: {e}")))?;
    if packed.len() < AEAD_TAG_LEN {
        return Err(SupplierSecretsError::msg(
            "encrypt credential produced short ciphertext",
        ));
    }
    let mut blob = Vec::with_capacity(AEAD_NONCE_LEN + packed.len());
    blob.extend_from_slice(&nonce);
    blob.extend_from_slice(&packed);
    Ok(format!(
        "{ENCRYPTED_PREFIX}{key_version}:{}:{}",
        alg.as_str(),
        B64.encode(blob)
    ))
}

/// 使用显式归属上下文 `(owner_kind, owner_id, field_name)` 解密 `enc:v3:` 凭据。
///
/// # Errors
///
/// 归属上下文为空、未加密明文、旧前缀、`key_version` 未加载、AAD 归属不匹配或认证标签失败时返回错误。
pub fn decrypt_secret_with_aad<'a>(
    value: &str,
    keyring: impl KeyringRef<'a>,
    owner_kind: &str,
    owner_id: &str,
    field_name: &str,
) -> Result<String, SupplierSecretsError> {
    validate_aad_scope(owner_kind, owner_id, field_name)?;
    if !is_encrypted_secret(value) {
        reject_legacy_at_rest_prefix(value)?;
        return Err(SupplierSecretsError::msg(
            "unencrypted secret is not allowed; expected enc:v3:<key_ver>:<alg>:<b64>",
        ));
    }
    let rest = &value[ENCRYPTED_PREFIX.len()..];
    let (key_version, after_ver) = rest.split_once(':').ok_or_else(|| {
        SupplierSecretsError::msg("invalid enc:v3 credential format (missing key_version)")
    })?;
    let (alg_raw, b64) = after_ver.split_once(':').ok_or_else(|| {
        SupplierSecretsError::msg("invalid enc:v3 credential format (missing alg)")
    })?;
    if key_version.is_empty() || alg_raw.is_empty() || b64.is_empty() {
        return Err(SupplierSecretsError::msg(
            "invalid enc:v3 credential format (empty segment)",
        ));
    }
    let kr = keyring.into_keyring();
    let master_key = kr.master_key_for_version(key_version).ok_or_else(|| {
        SupplierSecretsError::msg(format!(
            "root material key_version '{key_version}' not found in keyring"
        ))
    })?;
    let (alg_id, opener) = resolve_aead(AlgorithmRegistry::global(), alg_raw)?;
    let blob = B64
        .decode(b64.as_bytes())
        .map_err(|e| SupplierSecretsError::msg(format!("invalid credential ciphertext: {e}")))?;
    if blob.len() < AEAD_NONCE_LEN + AEAD_TAG_LEN {
        return Err(SupplierSecretsError::msg("credential ciphertext too short"));
    }
    let (nonce, ct) = blob.split_at(AEAD_NONCE_LEN);
    let derived = derive_secret_key(master_key, key_version)?;
    let key_ref = KeyRef::raw(KeyPurpose::KeyWrap, derived.to_vec());
    let aad = build_supplier_secret_aad(owner_kind, owner_id, field_name, alg_id.as_str());
    let pt = Zeroizing::new(
        opener
            .open(&key_ref, nonce, aad.as_bytes(), ct)
            .map_err(|_| {
                SupplierSecretsError::msg(
                    "decrypt credential failed (wrong key_version, AAD mismatch, or tampered ciphertext)",
                )
            })?,
    );
    std::str::from_utf8(&pt)
        .map(str::to_owned)
        .map_err(|_| SupplierSecretsError::msg("credential plaintext not utf-8"))
}

/// 绑定显式 `(owner_kind, owner_id)` 与字段名 `field_name = key` 加密凭据表。
///
/// # Errors
///
/// 任一字段加密失败时返回错误。
pub fn encrypt_credentials_map_with_owner<'a, S: std::hash::BuildHasher>(
    creds: &mut HashMap<String, String, S>,
    keyring: impl KeyringRef<'a>,
    owner_kind: &str,
    owner_id: &str,
) -> Result<(), SupplierSecretsError> {
    let kr = keyring.into_keyring();
    for (field_name, v) in creds.iter_mut() {
        if v.is_empty() || is_encrypted_secret(v) {
            continue;
        }
        *v = encrypt_secret_with_aad(v, &*kr, owner_kind, owner_id, field_name)?;
    }
    Ok(())
}

/// 解密绑定显式 `(owner_kind, owner_id)` 与字段名 `field_name = key` 的凭据表。
///
/// # Errors
///
/// 任一字段解密失败时返回错误。
pub fn decrypt_credentials_map_with_owner<'a, S: std::hash::BuildHasher>(
    creds: &mut HashMap<String, String, S>,
    keyring: impl KeyringRef<'a>,
    owner_kind: &str,
    owner_id: &str,
) -> Result<(), SupplierSecretsError> {
    let kr = keyring.into_keyring();
    for (field_name, v) in creds.iter_mut() {
        if v.is_empty() {
            continue;
        }
        *v = decrypt_secret_with_aad(v, &*kr, owner_kind, owner_id, field_name)?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn install_deterministic_test_keyring() -> Arc<RootMaterialKeyring> {
    if let Ok(existing) = supplier_secrets_key() {
        return existing;
    }
    let kr = RootMaterialKeyring::from_raw_keys(
        Some("v1".to_string()),
        true,
        [("v1".to_string(), [0x42u8; 32])],
    )
    .expect("deterministic test keyring");
    install_root_material_keyring(kr)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_keyring_v1() -> RootMaterialKeyring {
        RootMaterialKeyring::from_raw_keys(
            Some("v1".to_string()),
            true,
            [("v1".to_string(), [0x11u8; 32])],
        )
        .expect("v1 keyring")
    }

    #[test]
    fn roundtrip_enc_v3_and_cross_owner_aad_rejection() {
        let kr = test_keyring_v1();
        let enc = encrypt_secret_with_aad("s3cret", &kr, "supplier", "sup-1", "client_secret")
            .expect("encrypt");
        assert!(is_encrypted_secret(&enc));
        assert!(enc.starts_with("enc:v3:v1:aes-256-gcm:"));
        assert_eq!(
            decrypt_secret_with_aad(&enc, &kr, "supplier", "sup-1", "client_secret")
                .expect("decrypt"),
            "s3cret"
        );
        // 幂等
        assert_eq!(
            encrypt_secret_with_aad(&enc, &kr, "supplier", "sup-1", "client_secret")
                .expect("idempotent"),
            enc
        );

        // 跨供应商拷贝或跨字段替换必须触发 AAD 认证失败
        assert!(
            decrypt_secret_with_aad(&enc, &kr, "supplier", "sup-2", "client_secret").is_err(),
            "cross-supplier ciphertext transplant must fail"
        );
        assert!(
            decrypt_secret_with_aad(&enc, &kr, "supplier", "sup-1", "api_key").is_err(),
            "cross-field ciphertext transplant must fail"
        );
    }

    #[test]
    fn multi_version_keyring_decrypts_historical_v1_after_rekey_to_v2_and_blocks_expired_seal() {
        let kr_v1 = test_keyring_v1();
        let enc_v1 = encrypt_secret_with_alg_and_aad(
            "legacy-secret",
            &kr_v1,
            AlgorithmId::Chacha20Poly1305,
            "channel",
            "ch-9",
            "tls.client_key",
        )
        .expect("seal v1");
        assert!(enc_v1.starts_with("enc:v3:v1:chacha20-poly1305:"));

        let kr_v2 = RootMaterialKeyring::from_raw_keys(
            Some("v2".to_string()),
            true,
            [
                ("v1".to_string(), [0x11u8; 32]),
                ("v2".to_string(), [0x22u8; 32]),
            ],
        )
        .expect("v2 keyring");
        assert_eq!(
            decrypt_secret_with_aad(&enc_v1, &kr_v2, "channel", "ch-9", "tls.client_key")
                .expect("decrypt v1 with v2 keyring"),
            "legacy-secret"
        );
        let enc_v2 =
            encrypt_secret_with_aad("fresh-secret", &kr_v2, "channel", "ch-9", "tls.client_key")
                .expect("seal v2");
        assert!(enc_v2.starts_with("enc:v3:v2:aes-256-gcm:"));

        // Grace / expired license state: decryption allowed, new encryption disallowed.
        let kr_grace = RootMaterialKeyring::from_raw_keys(
            Some("v2".to_string()),
            false,
            [
                ("v1".to_string(), [0x11u8; 32]),
                ("v2".to_string(), [0x22u8; 32]),
            ],
        )
        .expect("grace keyring");
        assert_eq!(
            decrypt_secret_with_aad(&enc_v2, &kr_grace, "channel", "ch-9", "tls.client_key")
                .expect("decrypt in grace"),
            "fresh-secret"
        );
        assert!(
            encrypt_secret_with_aad("denied", &kr_grace, "channel", "ch-9", "tls.client_key")
                .is_err(),
            "new encryption must be rejected when issuance_allowed == false"
        );
    }

    #[test]
    fn rejects_legacy_enc_v2_enc_hex_and_plaintext_values() {
        let kr = test_keyring_v1();
        for legacy in ["enc:v2:aes-256-gcm:AAAA", "enc:deadbeef"] {
            assert!(
                decrypt_secret_with_aad(
                    legacy,
                    &kr,
                    SECRET_OWNER_KIND_SUPPLIER,
                    "sup-1",
                    "api_key"
                )
                .is_err(),
                "{legacy}"
            );
            assert!(
                encrypt_secret_with_aad(
                    legacy,
                    &kr,
                    SECRET_OWNER_KIND_SUPPLIER,
                    "sup-1",
                    "api_key"
                )
                .is_err(),
                "{legacy}"
            );
        }
        assert!(
            decrypt_secret_with_aad(
                "raw-plaintext-secret",
                &kr,
                SECRET_OWNER_KIND_SUPPLIER,
                "sup-1",
                "api_key"
            )
            .is_err(),
            "plaintext at-rest secret must be rejected"
        );
        assert!(
            decrypt_secret_with_aad("", &kr, SECRET_OWNER_KIND_SUPPLIER, "sup-1", "api_key")
                .is_err(),
            "empty direct secret must be rejected by decrypt_secret_with_aad"
        );
        let mut creds = HashMap::from([
            ("empty_optional".to_string(), String::new()),
            (
                "api_key".to_string(),
                encrypt_secret_with_aad(
                    "s3cret",
                    &kr,
                    SECRET_OWNER_KIND_SUPPLIER,
                    "sup-1",
                    "api_key",
                )
                .expect("encrypt"),
            ),
        ]);
        decrypt_credentials_map_with_owner(&mut creds, &kr, SECRET_OWNER_KIND_SUPPLIER, "sup-1")
            .expect("empty optional credential preserved");
        assert_eq!(creds.get("empty_optional").map(String::as_str), Some(""));
        assert_eq!(creds.get("api_key").map(String::as_str), Some("s3cret"));
    }

    #[test]
    fn shared_store_sealing_roundtrips_across_replicas_and_grace_fallback() {
        let kr_v1 = test_keyring_v1();
        let tenant_a = "11111111-1111-1111-1111-111111111111";
        let tenant_b = "22222222-2222-2222-2222-222222222222";
        let payload = br#"{"secret":"id-card-1234"}"#;

        let (ver, blob) = kr_v1
            .seal_shared_store("idempotency", tenant_a, "k1", payload)
            .expect("seal v1");
        assert_eq!(ver, "v1");
        assert!(!String::from_utf8_lossy(&blob).contains("id-card-1234"));

        // Separate replica with v1 + v2 keyring unseals historical v1 payload.
        let kr_v2 = RootMaterialKeyring::from_raw_keys(
            Some("v2".to_string()),
            true,
            [
                ("v1".to_string(), [0x11u8; 32]),
                ("v2".to_string(), [0x22u8; 32]),
            ],
        )
        .expect("v2 keyring");
        let opened = kr_v2
            .open_shared_store(&ver, "idempotency", tenant_a, "k1", &blob)
            .expect("cross-replica open");
        assert_eq!(opened, payload);

        // Cross-tenant, cross-domain, and cross-key AAD mismatches must fail.
        assert!(
            kr_v2
                .open_shared_store(&ver, "idempotency", tenant_b, "k1", &blob)
                .is_err()
        );
        assert!(
            kr_v2
                .open_shared_store(&ver, "response_cache", tenant_a, "k1", &blob)
                .is_err()
        );
        assert!(
            kr_v2
                .open_shared_store(&ver, "idempotency", tenant_a, "k2", &blob)
                .is_err()
        );

        // Grace period (issuance_allowed=false => current_key_version=None) falls back to latest lexicographical version.
        let kr_grace = RootMaterialKeyring::from_raw_keys(
            Some("v2".to_string()),
            false,
            [
                ("v1".to_string(), [0x11u8; 32]),
                ("v2".to_string(), [0x22u8; 32]),
            ],
        )
        .expect("grace keyring");
        assert_eq!(kr_grace.current_key_version(), None);
        let (grace_ver, grace_blob) = kr_grace
            .seal_shared_store("cbpro_fallback", tenant_a, "fb-1", payload)
            .expect("grace seal");
        assert_eq!(grace_ver, "v2");
        assert_eq!(
            kr_v2
                .open_shared_store(&grace_ver, "cbpro_fallback", tenant_a, "fb-1", &grace_blob)
                .expect("open grace blob"),
            payload
        );
    }

    #[test]
    fn api_key_hmac_hash_verify_supports_version_rotation_and_grace_period() {
        let secret = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let kr_v1 = RootMaterialKeyring::from_raw_keys(
            Some("v1".to_string()),
            true,
            [("v1".to_string(), [0x11u8; 32])],
        )
        .expect("v1 keyring");
        let stored_v1 = kr_v1.hash_api_key_secret(secret).expect("hash v1");
        assert!(stored_v1.starts_with("$hmac-sha256$v1$"));
        assert!(is_hmac_api_key_hash(&stored_v1));
        assert!(
            kr_v1
                .verify_api_key_secret(secret, &stored_v1)
                .expect("verify v1")
        );
        assert!(
            !kr_v1
                .verify_api_key_secret(b"wrong-secret", &stored_v1)
                .expect("wrong secret")
        );

        // Ensure HKDF domain separation from supplier secrets subkey.
        let sup_key = derive_secret_key(&[0x11u8; 32], "v1").expect("supplier subkey");
        let api_pepper = derive_api_key_pepper(&[0x11u8; 32], "v1").expect("api pepper");
        assert_ne!(*sup_key, *api_pepper);

        // Keyring rotated to v2 keeps verifying v1 hashes and issues v2 hashes.
        let kr_v2 = RootMaterialKeyring::from_raw_keys(
            Some("v2".to_string()),
            true,
            [
                ("v1".to_string(), [0x11u8; 32]),
                ("v2".to_string(), [0x22u8; 32]),
            ],
        )
        .expect("v2 keyring");
        assert!(
            kr_v2
                .verify_api_key_secret(secret, &stored_v1)
                .expect("verify v1 on v2")
        );
        let stored_v2 = kr_v2.hash_api_key_secret(secret).expect("hash v2");
        assert!(stored_v2.starts_with("$hmac-sha256$v2$"));
        assert_ne!(stored_v1, stored_v2);
        assert!(
            kr_v2
                .verify_api_key_secret(secret, &stored_v2)
                .expect("verify v2")
        );

        // Grace period disallows new issuance but allows verifying existing hashes.
        let kr_grace = RootMaterialKeyring::from_raw_keys(
            Some("v2".to_string()),
            false,
            [
                ("v1".to_string(), [0x11u8; 32]),
                ("v2".to_string(), [0x22u8; 32]),
            ],
        )
        .expect("grace keyring");
        assert!(kr_grace.hash_api_key_secret(secret).is_err());
        assert!(
            kr_grace
                .verify_api_key_secret(secret, &stored_v1)
                .expect("grace verify v1")
        );
        assert!(
            kr_grace
                .verify_api_key_secret(secret, &stored_v2)
                .expect("grace verify v2")
        );

        // Malformed hashes are rejected.
        assert!(
            kr_v2
                .verify_api_key_secret(secret, "$hmac-sha256$v2$short")
                .is_err()
        );
        assert!(
            kr_v2
                .verify_api_key_secret(secret, "$argon2id$v=19$foo")
                .is_err()
        );
        dummy_hmac_api_key_verify(secret);

        // Pre-parsed MAC verification matches full verify and rejects wrong secret / unknown version.
        let (ver, expected_mac) = parse_hmac_api_key_hash(&stored_v1).expect("parse v1");
        assert_eq!(ver, "v1");
        assert!(
            kr_v2
                .verify_parsed_api_key_mac(secret, ver, &expected_mac)
                .expect("parsed verify v1")
        );
        assert!(
            !kr_v2
                .verify_parsed_api_key_mac(b"wrong-secret", ver, &expected_mac)
                .expect("parsed reject wrong")
        );
        assert!(
            kr_v2
                .verify_parsed_api_key_mac(secret, "v999", &expected_mac)
                .is_err()
        );
        assert!(parse_hmac_api_key_hash("$hmac-sha256$v1$zz").is_err());
        assert!(parse_hmac_api_key_hash("$hmac-sha256$v1$extra$part").is_err());
        assert_eq!(
            *kr_grace.dummy_api_key_pepper,
            *derive_api_key_pepper(&[0x22u8; 32], "v2").expect("v2 pepper")
        );
    }
}
