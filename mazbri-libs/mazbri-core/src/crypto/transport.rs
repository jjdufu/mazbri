//! 租户 ↔ 网关传输信封：经 `mazbri-crypto` 注册表密封 / 打开（四向 HKDF 域分离 + 全元数据绑定）。

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hkdf::Hkdf;
use mazbri_crypto::aead::{AEAD_NONCE_LEN, AEAD_TAG_LEN};
use mazbri_crypto::id::{AlgorithmId, AlgorithmKind};
use mazbri_crypto::legacy::assert_not_legacy_or_allowed;
use mazbri_crypto::legacy_algs;
use mazbri_crypto::material::{KeyPurpose, KeyRef};
use mazbri_crypto::parse_algorithm_id;
use mazbri_crypto::profile::{TenantTransportProfile, TransportMode};
use mazbri_crypto::registry::AlgorithmRegistry;
use mazbri_crypto::sm::SM4_BLOCK_LEN;
use mazbri_crypto::traits::{AeadSeal, BlockCipher, CryptoError, Mac};
use mazbri_crypto::{SUITE_AES_256_GCM, resolve_suite};
use mazbri_crypto::{sm4_ecb_decrypt, sm4_ecb_encrypt};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use zeroize::Zeroizing;

/// 传输信封规范版本前缀。
pub const ENVELOPE_PROTOCOL_VERSION: &str = "v1";

/// 默认租户传输套件名（闭集 kebab-case；禁止再引入单一硬编码算法常量）。
#[must_use]
pub fn default_suite() -> &'static str {
    SUITE_AES_256_GCM
}

/// 租户传输主密钥字节数（`tenantSecretKey` 恒为 32 字节）。
pub const TENANT_SECRET_KEY_BYTES: usize = 32;
/// AEAD nonce / IV 字节数。
pub const AEAD_IV_BYTES: usize = AEAD_NONCE_LEN;
/// AEAD tag 字节数。
pub const AEAD_TAG_BYTES: usize = AEAD_TAG_LEN;
/// 传输防重放 nonce 原始字节数。
pub const NONCE_BYTES: usize = 16;
/// AES 分组 / CBC·CTR·CFB IV 长度。
pub const AES_BLOCK_IV_BYTES: usize = 16;

/// 传输信封方向（严格隔离客户端→网关请求与网关→客户端响应的密钥及认证上下文）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EnvelopeDirection {
    /// 客户端 → 网关请求（`"c2g"`）。
    #[serde(rename = "c2g")]
    ClientToGateway,
    /// 网关 → 客户端响应（`"g2c"`）。
    #[serde(rename = "g2c")]
    GatewayToClient,
}

impl EnvelopeDirection {
    /// 规范化方向标识字符串。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClientToGateway => "c2g",
            Self::GatewayToClient => "g2c",
        }
    }
}

/// 线上传输信封（算法字段为注册表 kebab-case id，单租户单密钥无版本模型）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TransportEnvelope {
    /// 是否含密文载荷。
    pub encrypted: bool,
    /// 数据算法（kebab-case，如 `aes-256-gcm`）。
    pub data_alg: String,
    /// 外挂 MAC 算法；AEAD 且不要求外层签名时可省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac_alg: Option<String>,
    /// Unix 秒时间戳。
    pub timestamp: i64,
    /// 防重放 nonce（base64url）。
    pub nonce: String,
    /// IV / AEAD nonce（标准 base64）。
    pub iv: String,
    /// 密文（标准 base64；不含 AEAD tag）。
    pub ciphertext: String,
    /// AEAD tag（标准 base64）；非 AEAD 时为空串。
    pub tag: String,
    /// MAC / 外层签名（hex）；无 MAC 时为空串。
    pub signature: String,
}

/// AEAD / 对称加密分段（base64 编码）。
#[derive(Debug, Clone)]
pub struct EncryptionParts {
    /// IV / nonce（标准 base64）。
    pub iv: String,
    /// 密文（标准 base64）。
    pub ciphertext: String,
    /// AEAD tag（标准 base64）；非 AEAD 为空。
    pub tag: String,
}

/// 传输加解密错误。
#[derive(Debug, thiserror::Error)]
pub enum TransportCryptoError {
    /// 密钥长度或材料不合算法要求。
    #[error("invalid key length")]
    InvalidKeyLength,
    /// IV / nonce 非法。
    #[error("invalid iv")]
    InvalidIv,
    /// 密文或 tag 编码/长度非法。
    #[error("invalid ciphertext or tag")]
    InvalidCiphertext,
    /// 加密失败。
    #[error("encrypt failed")]
    EncryptFailed,
    /// 解密或 AEAD 认证失败。
    #[error("decrypt failed")]
    DecryptFailed,
    /// MAC / 签名不匹配。
    #[error("signature mismatch")]
    SignatureMismatch,
    /// 签名编码非法。
    #[error("invalid hex signature")]
    InvalidSignature,
    /// 算法未登记或不支持。
    #[error("unsupported algorithm")]
    UnsupportedAlgorithm,
    /// Profile 与信封不一致或模式不允许。
    #[error("invalid transport profile: {0}")]
    InvalidProfile(String),
    /// 底层 `mazbri-crypto` 错误。
    #[error(transparent)]
    Crypto(#[from] CryptoError),
}

/// 传输信封头部认证元数据（用于构造规范化 AEAD AAD）。
#[derive(Debug, Clone, Copy)]
pub struct EnvelopeHeaderRef<'a> {
    /// 传输方向（`c2g` 或 `g2c`）。
    pub direction: EnvelopeDirection,
    /// 租户 ID。
    pub tenant_id: &'a str,
    /// HTTP 路径。
    pub http_path: &'a str,
    /// 数据算法 ID（kebab-case）。
    pub data_alg: &'a str,
    /// 外挂 MAC 算法 ID（无则为 `None`）。
    pub mac_alg: Option<&'a str>,
    /// Unix 秒时间戳。
    pub timestamp: i64,
    /// 防重放 nonce（base64url）。
    pub nonce: &'a str,
    /// IV（标准 base64）。
    pub iv_b64: &'a str,
}

/// 构造 AEAD AAD 规范串（绑定协议头、方向、租户、HTTP 路径、数据算法、MAC 算法、时间戳、nonce、IV）。
#[must_use]
pub fn canonical_envelope_aad(header: EnvelopeHeaderRef<'_>) -> String {
    let ts = header.timestamp.to_string();
    let mac_str = header.mac_alg.unwrap_or("");
    let dir_str = header.direction.as_str();
    let mut aad = String::with_capacity(
        ENVELOPE_PROTOCOL_VERSION.len()
            + dir_str.len()
            + header.tenant_id.len()
            + header.http_path.len()
            + header.data_alg.len()
            + mac_str.len()
            + ts.len()
            + header.nonce.len()
            + header.iv_b64.len()
            + 8,
    );
    aad.push_str(ENVELOPE_PROTOCOL_VERSION);
    aad.push('\n');
    aad.push_str(dir_str);
    aad.push('\n');
    aad.push_str(header.tenant_id);
    aad.push('\n');
    aad.push_str(header.http_path);
    aad.push('\n');
    aad.push_str(header.data_alg);
    aad.push('\n');
    aad.push_str(mac_str);
    aad.push('\n');
    aad.push_str(&ts);
    aad.push('\n');
    aad.push_str(header.nonce);
    aad.push('\n');
    aad.push_str(header.iv_b64);
    aad
}

/// 构造外挂 MAC 规范待签串（在 [`canonical_envelope_aad`] 基础上追加 `ciphertext` 与 `tag`）。
#[must_use]
pub fn canonical_signature_payload(
    envelope: &TransportEnvelope,
    direction: EnvelopeDirection,
    tenant_id: &str,
    http_path: &str,
) -> String {
    let prefix = canonical_envelope_aad(EnvelopeHeaderRef {
        direction,
        tenant_id,
        http_path,
        data_alg: &envelope.data_alg,
        mac_alg: envelope.mac_alg.as_deref(),
        timestamp: envelope.timestamp,
        nonce: &envelope.nonce,
        iv_b64: &envelope.iv,
    });
    let mut payload =
        String::with_capacity(prefix.len() + envelope.ciphertext.len() + envelope.tag.len() + 2);
    payload.push_str(&prefix);
    payload.push('\n');
    payload.push_str(&envelope.ciphertext);
    payload.push('\n');
    payload.push_str(&envelope.tag);
    payload
}

/// 从 32 字节租户传输主密钥派生单向加密子密钥（`HKDF-SHA256`）。
///
/// - `salt = tenant_id.as_bytes()`
/// - `info = "mazbri-transport-v1|{tenant_id}|{c2g|g2c}|enc"`
///
/// # Errors
///
/// 主密钥非 32 字节、租户标识为空或数据算法不受支持时返回错误。
pub fn derive_transport_enc_key(
    master_key: &[u8],
    tenant_id: &str,
    direction: EnvelopeDirection,
    data_alg: AlgorithmId,
) -> Result<Zeroizing<Vec<u8>>, TransportCryptoError> {
    if master_key.len() != TENANT_SECRET_KEY_BYTES {
        return Err(TransportCryptoError::InvalidKeyLength);
    }
    if tenant_id.trim().is_empty() {
        return Err(TransportCryptoError::InvalidProfile(
            "tenant_id must not be empty".to_owned(),
        ));
    }
    let key_len = data_key_len(data_alg)?;
    let hk = Hkdf::<Sha256>::new(Some(tenant_id.as_bytes()), master_key);
    let info = format!("mazbri-transport-v1|{tenant_id}|{}|enc", direction.as_str());
    let mut out = Zeroizing::new(vec![0u8; key_len]);
    hk.expand(info.as_bytes(), out.as_mut_slice())
        .map_err(|_| TransportCryptoError::InvalidKeyLength)?;
    Ok(out)
}

/// 从 32 字节租户传输主密钥派生单向 MAC 子密钥（32 字节，`HKDF-SHA256`）。
///
/// - `salt = tenant_id.as_bytes()`
/// - `info = "mazbri-transport-v1|{tenant_id}|{c2g|g2c}|mac"`
///
/// # Errors
///
/// 主密钥非 32 字节或租户标识为空时返回错误。
pub fn derive_transport_mac_key(
    master_key: &[u8],
    tenant_id: &str,
    direction: EnvelopeDirection,
) -> Result<Zeroizing<[u8; TENANT_SECRET_KEY_BYTES]>, TransportCryptoError> {
    if master_key.len() != TENANT_SECRET_KEY_BYTES {
        return Err(TransportCryptoError::InvalidKeyLength);
    }
    if tenant_id.trim().is_empty() {
        return Err(TransportCryptoError::InvalidProfile(
            "tenant_id must not be empty".to_owned(),
        ));
    }
    let hk = Hkdf::<Sha256>::new(Some(tenant_id.as_bytes()), master_key);
    let info = format!("mazbri-transport-v1|{tenant_id}|{}|mac", direction.as_str());
    let mut out = Zeroizing::new([0u8; TENANT_SECRET_KEY_BYTES]);
    hk.expand(info.as_bytes(), out.as_mut_slice())
        .map_err(|_| TransportCryptoError::InvalidKeyLength)?;
    Ok(out)
}

/// 绑定单一租户主密钥的双向预派生传输子密钥（`Zeroizing` 内存安全擦除）。
///
/// 因 `HKDF-SHA256` 展开长度不超过 32 字节且 `info` 仅绑定 `(tenant_id, direction, enc|mac)`，
/// 预派生 32 字节 `enc` / `mac` 根输出后，各数据算法直接切片取前 `data_key_len(data_alg)` 字节，
/// 请求热路径零锁、零堆分配、零重复 HKDF 计算。
pub struct TransportKeyMaterial {
    c2g_enc: Zeroizing<[u8; TENANT_SECRET_KEY_BYTES]>,
    g2c_enc: Zeroizing<[u8; TENANT_SECRET_KEY_BYTES]>,
    c2g_mac: Zeroizing<[u8; TENANT_SECRET_KEY_BYTES]>,
    g2c_mac: Zeroizing<[u8; TENANT_SECRET_KEY_BYTES]>,
}

impl core::fmt::Debug for TransportKeyMaterial {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TransportKeyMaterial")
            .finish_non_exhaustive()
    }
}

impl TransportKeyMaterial {
    /// 从 32 字节租户主密钥一次性派生 `c2g` / `g2c` 双向加密与 MAC 子密钥。
    ///
    /// # Errors
    ///
    /// 主密钥非 32 字节或租户标识为空时返回错误。
    pub fn derive(master_key: &[u8], tenant_id: &str) -> Result<Self, TransportCryptoError> {
        if master_key.len() != TENANT_SECRET_KEY_BYTES {
            return Err(TransportCryptoError::InvalidKeyLength);
        }
        if tenant_id.trim().is_empty() {
            return Err(TransportCryptoError::InvalidProfile(
                "tenant_id must not be empty".to_owned(),
            ));
        }
        let hk = Hkdf::<Sha256>::new(Some(tenant_id.as_bytes()), master_key);
        let expand_32 =
            |direction: EnvelopeDirection,
             purpose: &str|
             -> Result<Zeroizing<[u8; TENANT_SECRET_KEY_BYTES]>, TransportCryptoError> {
                let info = format!(
                    "mazbri-transport-v1|{tenant_id}|{}|{purpose}",
                    direction.as_str()
                );
                let mut out = Zeroizing::new([0u8; TENANT_SECRET_KEY_BYTES]);
                hk.expand(info.as_bytes(), out.as_mut_slice())
                    .map_err(|_| TransportCryptoError::InvalidKeyLength)?;
                Ok(out)
            };
        Ok(Self {
            c2g_enc: expand_32(EnvelopeDirection::ClientToGateway, "enc")?,
            g2c_enc: expand_32(EnvelopeDirection::GatewayToClient, "enc")?,
            c2g_mac: expand_32(EnvelopeDirection::ClientToGateway, "mac")?,
            g2c_mac: expand_32(EnvelopeDirection::GatewayToClient, "mac")?,
        })
    }

    /// 按方向与数据算法借用预派生加密子密钥切片。
    ///
    /// # Errors
    ///
    /// 非已实现传输数据算法时返回 [`TransportCryptoError::UnsupportedAlgorithm`]。
    pub fn enc_key(
        &self,
        direction: EnvelopeDirection,
        data_alg: AlgorithmId,
    ) -> Result<&[u8], TransportCryptoError> {
        let key_len = data_key_len(data_alg)?;
        let full = match direction {
            EnvelopeDirection::ClientToGateway => self.c2g_enc.as_slice(),
            EnvelopeDirection::GatewayToClient => self.g2c_enc.as_slice(),
        };
        full.get(..key_len)
            .ok_or(TransportCryptoError::InvalidKeyLength)
    }

    /// 按方向借用预派生 32 字节 MAC 子密钥切片。
    #[must_use]
    pub fn mac_key(&self, direction: EnvelopeDirection) -> &[u8] {
        match direction {
            EnvelopeDirection::ClientToGateway => self.c2g_mac.as_slice(),
            EnvelopeDirection::GatewayToClient => self.g2c_mac.as_slice(),
        }
    }
}

/// 数据算法所需 IV / nonce 长度。
///
/// # Errors
///
/// 非传输侧数据算法时返回 [`TransportCryptoError::UnsupportedAlgorithm`]。
pub fn iv_len_for(data_alg: AlgorithmId) -> Result<usize, TransportCryptoError> {
    match data_alg.kind() {
        AlgorithmKind::Aead => Ok(AEAD_IV_BYTES),
        AlgorithmKind::BlockCipher => match data_alg {
            AlgorithmId::Sm4CbcPkcs7 | AlgorithmId::Sm4Ctr => Ok(SM4_BLOCK_LEN),
            AlgorithmId::Aes256Cbc
            | AlgorithmId::Aes128Cbc
            | AlgorithmId::Aes256Ctr
            | AlgorithmId::Aes128Ctr
            | AlgorithmId::Aes256Cfb
            | AlgorithmId::Aes128Cfb => Ok(AES_BLOCK_IV_BYTES),
            AlgorithmId::DesCbcPkcs5 => Ok(8),
            AlgorithmId::Aes256Ecb | AlgorithmId::Aes128Ecb | AlgorithmId::Sm4EcbPkcs7 => Ok(0),
            _ => Err(TransportCryptoError::UnsupportedAlgorithm),
        },
        _ => Err(TransportCryptoError::UnsupportedAlgorithm),
    }
}

/// 数据算法所需密钥字节数。
///
/// # Errors
///
/// 非已实现传输数据算法时返回 [`TransportCryptoError::UnsupportedAlgorithm`]。
pub fn data_key_len(data_alg: AlgorithmId) -> Result<usize, TransportCryptoError> {
    match data_alg {
        AlgorithmId::Aes128Gcm
        | AlgorithmId::Aes128Cbc
        | AlgorithmId::Aes128Ctr
        | AlgorithmId::Aes128Cfb
        | AlgorithmId::Aes128Ecb
        | AlgorithmId::Sm4CbcPkcs7
        | AlgorithmId::Sm4Ctr
        | AlgorithmId::Sm4EcbPkcs7 => Ok(16),
        AlgorithmId::Aes192Gcm => Ok(24),
        AlgorithmId::Aes256Gcm
        | AlgorithmId::Chacha20Poly1305
        | AlgorithmId::Aes256Cbc
        | AlgorithmId::Aes256Ctr
        | AlgorithmId::Aes256Cfb
        | AlgorithmId::Aes256Ecb => Ok(32),
        AlgorithmId::DesCbcPkcs5 => Ok(8),
        _ => Err(TransportCryptoError::UnsupportedAlgorithm),
    }
}

/// 传输层原语句柄：算法注册表 + legacy 闸门。
#[derive(Debug, Clone, Copy)]
pub struct TransportCipher<'a> {
    /// 算法注册表。
    pub registry: &'a AlgorithmRegistry,
    /// 是否放行 legacy 算法（取自租户 Profile `allow_insecure`）。
    pub allow_insecure: bool,
}

impl<'a> TransportCipher<'a> {
    /// 严格模式（拒绝 legacy），平台内部密钥封装等场景使用。
    #[must_use]
    pub const fn strict(registry: &'a AlgorithmRegistry) -> Self {
        Self {
            registry,
            allow_insecure: false,
        }
    }

    /// 按租户 Profile 的 `allow_insecure` 构造。
    #[must_use]
    pub const fn for_profile(
        registry: &'a AlgorithmRegistry,
        profile: &TenantTransportProfile,
    ) -> Self {
        Self {
            registry,
            allow_insecure: profile.allow_insecure,
        }
    }
}

/// 使用注册表 MAC 对载荷签名，返回 hex。
///
/// # Errors
///
/// 算法未登记或密钥非法时返回错误。
pub fn sign_payload(
    cipher: TransportCipher<'_>,
    mac_alg: AlgorithmId,
    key: &[u8],
    payload: &str,
) -> Result<String, TransportCryptoError> {
    let key_ref = KeyRef::raw(KeyPurpose::Mac, key.to_vec());
    let tag = mac_sign(cipher, mac_alg, &key_ref, payload.as_bytes())?;
    Ok(hex::encode(tag))
}

/// 校验 hex MAC。
///
/// # Errors
///
/// 编码非法或标签不匹配时返回错误。
pub fn verify_payload_signature(
    cipher: TransportCipher<'_>,
    mac_alg: AlgorithmId,
    key: &[u8],
    payload: &str,
    signature_hex: &str,
) -> Result<(), TransportCryptoError> {
    let key_ref = KeyRef::raw(KeyPurpose::Mac, key.to_vec());
    let actual =
        hex::decode(signature_hex.trim()).map_err(|_| TransportCryptoError::InvalidSignature)?;
    let verified = if mac_alg == AlgorithmId::HmacMd5 {
        legacy_algs::hmac_md5_verify(cipher.allow_insecure, &key_ref, payload.as_bytes(), &actual)
    } else {
        cipher
            .registry
            .mac(mac_alg)?
            .verify(&key_ref, payload.as_bytes(), &actual)
    };
    verified.map_err(|err| match err {
        CryptoError::AuthenticationFailed => TransportCryptoError::SignatureMismatch,
        other => TransportCryptoError::Crypto(other),
    })
}

/// 按算法密封明文（AEAD 或需外挂 MAC 的对称模式）。
///
/// # Errors
///
/// 算法/密钥/IV 非法或底层加密失败时返回错误。
pub fn encrypt_with_alg(
    cipher: TransportCipher<'_>,
    data_alg: AlgorithmId,
    key: &[u8],
    plaintext: &[u8],
    aad: &[u8],
) -> Result<EncryptionParts, TransportCryptoError> {
    let iv_len = iv_len_for(data_alg)?;
    let iv = random_bytes(iv_len);
    encrypt_with_alg_iv(cipher, data_alg, key, &iv, plaintext, aad)
}

/// 指定 IV 的密封。
///
/// # Errors
///
/// 算法/密钥/IV 非法或底层加密失败时返回错误。
pub fn encrypt_with_alg_iv(
    cipher: TransportCipher<'_>,
    data_alg: AlgorithmId,
    key: &[u8],
    iv: &[u8],
    plaintext: &[u8],
    aad: &[u8],
) -> Result<EncryptionParts, TransportCryptoError> {
    let expect = iv_len_for(data_alg)?;
    if iv.len() != expect {
        return Err(TransportCryptoError::InvalidIv);
    }
    match data_alg.kind() {
        AlgorithmKind::Aead => {
            let sealer = cipher.registry.aead(data_alg)?;
            let key_ref = KeyRef::raw(KeyPurpose::DataEncryption, key.to_vec());
            let packed = sealer
                .seal(&key_ref, iv, aad, plaintext)
                .map_err(|err| match err {
                    CryptoError::InvalidKey { .. } => TransportCryptoError::InvalidKeyLength,
                    other => TransportCryptoError::Crypto(other),
                })?;
            let split_at = packed
                .len()
                .checked_sub(AEAD_TAG_BYTES)
                .ok_or(TransportCryptoError::EncryptFailed)?;
            let (ciphertext, tag) = packed.split_at(split_at);
            Ok(EncryptionParts {
                iv: STANDARD.encode(iv),
                ciphertext: STANDARD.encode(ciphertext),
                tag: STANDARD.encode(tag),
            })
        }
        AlgorithmKind::BlockCipher => {
            let key_ref = KeyRef::raw(KeyPurpose::DataEncryption, key.to_vec());
            let ciphertext = encrypt_block(cipher, data_alg, &key_ref, iv, plaintext)?;
            Ok(EncryptionParts {
                iv: STANDARD.encode(iv),
                ciphertext: STANDARD.encode(ciphertext),
                tag: String::new(),
            })
        }
        _ => Err(TransportCryptoError::UnsupportedAlgorithm),
    }
}

/// 按算法打开密文。
///
/// # Errors
///
/// 算法/密钥/编码非法或认证失败时返回错误。
pub fn decrypt_with_alg(
    cipher: TransportCipher<'_>,
    data_alg: AlgorithmId,
    key: &[u8],
    iv_b64: &str,
    ciphertext_b64: &str,
    tag_b64: &str,
    aad: &[u8],
) -> Result<Vec<u8>, TransportCryptoError> {
    let iv = STANDARD
        .decode(iv_b64)
        .map_err(|_| TransportCryptoError::InvalidIv)?;
    let expect = iv_len_for(data_alg)?;
    if iv.len() != expect {
        return Err(TransportCryptoError::InvalidIv);
    }
    let ciphertext = STANDARD
        .decode(ciphertext_b64)
        .map_err(|_| TransportCryptoError::InvalidCiphertext)?;
    match data_alg.kind() {
        AlgorithmKind::Aead => {
            let tag = STANDARD
                .decode(tag_b64)
                .map_err(|_| TransportCryptoError::InvalidCiphertext)?;
            if tag.len() != AEAD_TAG_BYTES {
                return Err(TransportCryptoError::InvalidCiphertext);
            }
            let mut combined = ciphertext;
            combined.extend_from_slice(&tag);
            let opener = cipher.registry.aead(data_alg)?;
            let key_ref = KeyRef::raw(KeyPurpose::DataEncryption, key.to_vec());
            opener
                .open(&key_ref, &iv, aad, &combined)
                .map_err(|err| match err {
                    CryptoError::AuthenticationFailed => TransportCryptoError::DecryptFailed,
                    CryptoError::InvalidKey { .. } => TransportCryptoError::InvalidKeyLength,
                    other => TransportCryptoError::Crypto(other),
                })
        }
        AlgorithmKind::BlockCipher => {
            if !tag_b64.is_empty() {
                return Err(TransportCryptoError::InvalidCiphertext);
            }
            let key_ref = KeyRef::raw(KeyPurpose::DataEncryption, key.to_vec());
            decrypt_block(cipher, data_alg, &key_ref, &iv, &ciphertext)
        }
        _ => Err(TransportCryptoError::UnsupportedAlgorithm),
    }
}

#[must_use]
pub fn generate_nonce_base64url() -> String {
    let nonce: [u8; NONCE_BYTES] = rand::random();
    URL_SAFE_NO_PAD.encode(nonce)
}

/// 校验信封算法字段为闭集 kebab-case，且相对 Profile 生效算法一致。
///
/// # Errors
///
/// 未加密、算法未知/冲突、缺少要求的 `mac_alg` 或不在注册表时返回错误。
pub fn validate_transport_algorithms(
    envelope: &TransportEnvelope,
    profile: &TenantTransportProfile,
    registry: &AlgorithmRegistry,
) -> Result<(), TransportCryptoError> {
    if !envelope.encrypted {
        return Err(TransportCryptoError::UnsupportedAlgorithm);
    }
    profile.validate(registry)?;
    let data_alg = parse_algorithm_id(&envelope.data_alg)?;
    let _ = registry.get(data_alg)?;
    assert_not_legacy_or_allowed(data_alg, profile.allow_insecure)?;

    let envelope_mac = match envelope.mac_alg.as_deref() {
        Some(raw) => {
            let mac = parse_algorithm_id(raw)?;
            let _ = registry.get(mac)?;
            assert_not_legacy_or_allowed(mac, profile.allow_insecure)?;
            Some(mac)
        }
        None => None,
    };

    let (expect_data, expect_mac) = profile.effective_algs()?;
    let expect_data = expect_data.ok_or_else(|| {
        TransportCryptoError::InvalidProfile("profile has no data_alg".to_owned())
    })?;
    if expect_mac.is_none() && profile.require_signature {
        return Err(TransportCryptoError::InvalidProfile(
            "require_signature needs mac_alg".to_owned(),
        ));
    }
    if data_alg != expect_data {
        return Err(TransportCryptoError::InvalidProfile(format!(
            "envelope data_alg {data_alg} != profile {expect_data}"
        )));
    }
    if envelope_mac != expect_mac {
        return Err(TransportCryptoError::InvalidProfile(format!(
            "envelope mac_alg {envelope_mac:?} != profile {expect_mac:?}"
        )));
    }
    Ok(())
}

/// [`seal_envelope`] 入参。
#[derive(Debug, Clone, Copy)]
pub struct SealEnvelopeParams<'a> {
    /// 租户传输 Profile。
    pub profile: &'a TenantTransportProfile,
    /// 算法注册表。
    pub registry: &'a AlgorithmRegistry,
    /// 32 字节租户传输主密钥（内部按 `tenant_id` + `direction` 派生独立加密/MAC 子密钥）。
    pub master_key: &'a [u8],
    /// 传输方向（`c2g` 或 `g2c`）。
    pub direction: EnvelopeDirection,
    /// 租户 id。
    pub tenant_id: &'a str,
    /// HTTP 路径。
    pub http_path: &'a str,
    /// 明文载荷。
    pub plaintext: &'a [u8],
    /// Unix 秒时间戳。
    pub timestamp: i64,
}

/// 按 Profile 密封传输信封。
///
/// # Errors
///
/// Profile 非法、算法/密钥不合要求或加密失败时返回错误。
pub fn seal_envelope(
    params: SealEnvelopeParams<'_>,
) -> Result<TransportEnvelope, TransportCryptoError> {
    seal_envelope_deterministic(params, random_bytes, generate_nonce_base64url())
}

/// [`seal_envelope_with_keys`] 入参（调用方已完成 `profile.validate(registry)` 与子密钥预派生）。
#[derive(Debug, Clone, Copy)]
pub struct SealEnvelopeWithKeysParams<'a> {
    /// 已校验的租户传输 Profile。
    pub profile: &'a TenantTransportProfile,
    /// 生效的数据算法。
    pub data_alg: AlgorithmId,
    /// 生效的外挂 MAC 算法（若有）。
    pub mac_alg: Option<AlgorithmId>,
    /// 算法注册表。
    pub registry: &'a AlgorithmRegistry,
    /// 已按 `(master_key, tenant_id, direction, data_alg)` 派生的加密子密钥。
    pub enc_key: &'a [u8],
    /// 已按 `(master_key, tenant_id, direction)` 派生的 MAC 子密钥（`mac_alg.is_some()` 时必填）。
    pub mac_key: Option<&'a [u8]>,
    /// 传输方向（`c2g` 或 `g2c`）。
    pub direction: EnvelopeDirection,
    /// 租户 id。
    pub tenant_id: &'a str,
    /// HTTP 路径。
    pub http_path: &'a str,
    /// 明文载荷。
    pub plaintext: &'a [u8],
    /// Unix 秒时间戳。
    pub timestamp: i64,
}

/// [`open_envelope_with_keys`] 入参（调用方已完成 `profile.validate(registry)` 与子密钥预派生）。
#[derive(Debug, Clone, Copy)]
pub struct OpenEnvelopeWithKeysParams<'a> {
    /// 已校验的租户传输 Profile。
    pub profile: &'a TenantTransportProfile,
    /// 生效的数据算法。
    pub data_alg: AlgorithmId,
    /// 生效的外挂 MAC 算法（若有）。
    pub mac_alg: Option<AlgorithmId>,
    /// 算法注册表。
    pub registry: &'a AlgorithmRegistry,
    /// 已按 `(master_key, tenant_id, direction, data_alg)` 派生的加密子密钥。
    pub enc_key: &'a [u8],
    /// 已按 `(master_key, tenant_id, direction)` 派生的 MAC 子密钥（`mac_alg.is_some()` 时必填）。
    pub mac_key: Option<&'a [u8]>,
    /// 传输方向（`c2g` 或 `g2c`）。
    pub direction: EnvelopeDirection,
    /// 租户 id。
    pub tenant_id: &'a str,
    /// HTTP 路径。
    pub http_path: &'a str,
    /// 待打开的传输信封。
    pub envelope: &'a TransportEnvelope,
}

/// 使用已校验 Profile 与预派生子密钥密封传输信封（热路径零重复校验与 HKDF）。
///
/// # Errors
///
/// 模式不允许、密钥长度不匹配或加密/签名失败时返回错误。
pub fn seal_envelope_with_keys(
    params: SealEnvelopeWithKeysParams<'_>,
) -> Result<TransportEnvelope, TransportCryptoError> {
    seal_envelope_with_keys_deterministic(params, random_bytes, generate_nonce_base64url())
}

fn seal_envelope_with_keys_deterministic(
    params: SealEnvelopeWithKeysParams<'_>,
    make_iv: impl FnOnce(usize) -> Vec<u8>,
    nonce: String,
) -> Result<TransportEnvelope, TransportCryptoError> {
    let SealEnvelopeWithKeysParams {
        profile,
        data_alg,
        mac_alg,
        registry,
        enc_key,
        mac_key,
        direction,
        tenant_id,
        http_path,
        plaintext,
        timestamp,
    } = params;
    if matches!(profile.mode, TransportMode::None) {
        return Err(TransportCryptoError::InvalidProfile(
            "mode=none cannot seal".to_owned(),
        ));
    }
    if enc_key.len() != data_key_len(data_alg)? {
        return Err(TransportCryptoError::InvalidKeyLength);
    }
    let cipher = TransportCipher::for_profile(registry, profile);
    let iv = make_iv(iv_len_for(data_alg)?);
    let iv_b64 = STANDARD.encode(&iv);
    let aad = canonical_envelope_aad(EnvelopeHeaderRef {
        direction,
        tenant_id,
        http_path,
        data_alg: data_alg.as_str(),
        mac_alg: mac_alg.map(AlgorithmId::as_str),
        timestamp,
        nonce: &nonce,
        iv_b64: &iv_b64,
    });
    let parts = encrypt_with_alg_iv(cipher, data_alg, enc_key, &iv, plaintext, aad.as_bytes())?;
    let mut envelope = TransportEnvelope {
        encrypted: true,
        data_alg: data_alg.as_str().to_owned(),
        mac_alg: mac_alg.map(|id| id.as_str().to_owned()),
        timestamp,
        nonce,
        iv: parts.iv,
        ciphertext: parts.ciphertext,
        tag: parts.tag,
        signature: String::new(),
    };

    if let Some(mac_id) = mac_alg {
        let mac_key = mac_key.ok_or(TransportCryptoError::InvalidKeyLength)?;
        let payload = canonical_signature_payload(&envelope, direction, tenant_id, http_path);
        envelope.signature = sign_payload(cipher, mac_id, mac_key, &payload)?;
    }
    Ok(envelope)
}

/// 指定 IV 生成器与固定 `nonce` 的密封实现（供协议测试向量复现使用）。
///
/// # Errors
///
/// 同 [`seal_envelope`]。
pub fn seal_envelope_deterministic(
    params: SealEnvelopeParams<'_>,
    make_iv: impl FnOnce(usize) -> Vec<u8>,
    nonce: String,
) -> Result<TransportEnvelope, TransportCryptoError> {
    let SealEnvelopeParams {
        profile,
        registry,
        master_key,
        direction,
        tenant_id,
        http_path,
        plaintext,
        timestamp,
    } = params;
    if matches!(profile.mode, TransportMode::None) {
        return Err(TransportCryptoError::InvalidProfile(
            "mode=none cannot seal".to_owned(),
        ));
    }
    profile.validate(registry)?;
    let (data_alg, mac_alg) = profile.effective_algs()?;
    let data_alg = data_alg
        .ok_or_else(|| TransportCryptoError::InvalidProfile("missing data_alg".to_owned()))?;
    assert_not_legacy_or_allowed(data_alg, profile.allow_insecure)?;
    if let Some(mac) = mac_alg {
        assert_not_legacy_or_allowed(mac, profile.allow_insecure)?;
    }
    if mac_alg.is_none() && profile.require_signature {
        return Err(TransportCryptoError::InvalidProfile(
            "require_signature needs mac_alg".to_owned(),
        ));
    }

    let enc_key = derive_transport_enc_key(master_key, tenant_id, direction, data_alg)?;
    let mac_key = if mac_alg.is_some() {
        Some(derive_transport_mac_key(master_key, tenant_id, direction)?)
    } else {
        None
    };
    seal_envelope_with_keys_deterministic(
        SealEnvelopeWithKeysParams {
            profile,
            data_alg,
            mac_alg,
            registry,
            enc_key: enc_key.as_slice(),
            mac_key: mac_key.as_ref().map(|k| k.as_slice()),
            direction,
            tenant_id,
            http_path,
            plaintext,
            timestamp,
        },
        make_iv,
        nonce,
    )
}

/// 使用已校验 Profile 与预派生子密钥打开传输信封（热路径零重复 Profile 校验与 HKDF）。
///
/// # Errors
///
/// 算法不一致、方向不匹配、签名失败或解密失败时返回错误。
pub fn open_envelope_with_keys(
    params: OpenEnvelopeWithKeysParams<'_>,
) -> Result<Vec<u8>, TransportCryptoError> {
    let OpenEnvelopeWithKeysParams {
        profile,
        data_alg,
        mac_alg,
        registry,
        enc_key,
        mac_key,
        direction,
        tenant_id,
        http_path,
        envelope,
    } = params;
    if !envelope.encrypted {
        return Err(TransportCryptoError::UnsupportedAlgorithm);
    }
    if envelope.data_alg != data_alg.as_str() {
        let env_alg = parse_algorithm_id(&envelope.data_alg)?;
        let _ = registry.get(env_alg)?;
        assert_not_legacy_or_allowed(env_alg, profile.allow_insecure)?;
        return Err(TransportCryptoError::InvalidProfile(format!(
            "envelope data_alg {env_alg} != profile {data_alg}"
        )));
    }
    if envelope.mac_alg.as_deref() != mac_alg.map(AlgorithmId::as_str) {
        let env_mac = match envelope.mac_alg.as_deref() {
            Some(raw) => {
                let mac = parse_algorithm_id(raw)?;
                let _ = registry.get(mac)?;
                assert_not_legacy_or_allowed(mac, profile.allow_insecure)?;
                Some(mac)
            }
            None => None,
        };
        return Err(TransportCryptoError::InvalidProfile(format!(
            "envelope mac_alg {env_mac:?} != profile {mac_alg:?}"
        )));
    }
    let cipher = TransportCipher::for_profile(registry, profile);
    if let Some(mac_id) = mac_alg {
        let mac_key = mac_key.ok_or(TransportCryptoError::InvalidKeyLength)?;
        let payload = canonical_signature_payload(envelope, direction, tenant_id, http_path);
        verify_payload_signature(cipher, mac_id, mac_key, &payload, &envelope.signature)?;
    } else if !envelope.signature.is_empty() {
        return Err(TransportCryptoError::InvalidProfile(
            "signature present without mac_alg".to_owned(),
        ));
    }
    if enc_key.len() != data_key_len(data_alg)? {
        return Err(TransportCryptoError::InvalidKeyLength);
    }
    let aad = canonical_envelope_aad(EnvelopeHeaderRef {
        direction,
        tenant_id,
        http_path,
        data_alg: &envelope.data_alg,
        mac_alg: envelope.mac_alg.as_deref(),
        timestamp: envelope.timestamp,
        nonce: &envelope.nonce,
        iv_b64: &envelope.iv,
    });
    decrypt_with_alg(
        cipher,
        data_alg,
        enc_key,
        &envelope.iv,
        &envelope.ciphertext,
        &envelope.tag,
        aad.as_bytes(),
    )
}

/// 按 Profile 与期望方向打开传输信封。
///
/// # Errors
///
/// 算法不一致、方向不匹配、签名失败或解密失败时返回错误。
pub fn open_envelope(
    profile: &TenantTransportProfile,
    registry: &AlgorithmRegistry,
    master_key: &[u8],
    direction: EnvelopeDirection,
    tenant_id: &str,
    http_path: &str,
    envelope: &TransportEnvelope,
) -> Result<Vec<u8>, TransportCryptoError> {
    validate_transport_algorithms(envelope, profile, registry)?;
    let (data_alg, mac_alg) = profile.effective_algs()?;
    let data_alg = data_alg.ok_or_else(|| {
        TransportCryptoError::InvalidProfile("profile has no data_alg".to_owned())
    })?;
    if mac_alg.is_none() && !envelope.signature.is_empty() {
        return Err(TransportCryptoError::InvalidProfile(
            "signature present without mac_alg".to_owned(),
        ));
    }
    let mac_key = if mac_alg.is_some() {
        Some(derive_transport_mac_key(master_key, tenant_id, direction)?)
    } else {
        None
    };
    let enc_key = derive_transport_enc_key(master_key, tenant_id, direction, data_alg)?;
    open_envelope_with_keys(OpenEnvelopeWithKeysParams {
        profile,
        data_alg,
        mac_alg,
        registry,
        enc_key: enc_key.as_slice(),
        mac_key: mac_key.as_ref().map(|k| k.as_slice()),
        direction,
        tenant_id,
        http_path,
        envelope,
    })
}

/// 解析默认套件的数据算法 id。
#[must_use]
pub fn default_data_alg() -> AlgorithmId {
    resolve_suite(default_suite()).map_or(AlgorithmId::Aes256Gcm, |suite| suite.data_alg)
}

fn map_block_error(err: CryptoError) -> TransportCryptoError {
    match err {
        CryptoError::InvalidKey { .. } => TransportCryptoError::InvalidKeyLength,
        CryptoError::InvalidInput { .. } => TransportCryptoError::DecryptFailed,
        other => TransportCryptoError::Crypto(other),
    }
}

fn mac_sign(
    cipher: TransportCipher<'_>,
    mac_alg: AlgorithmId,
    key: &KeyRef,
    message: &[u8],
) -> Result<Vec<u8>, TransportCryptoError> {
    if mac_alg == AlgorithmId::HmacMd5 {
        return Ok(legacy_algs::hmac_md5_sign(
            cipher.allow_insecure,
            key,
            message,
        )?);
    }
    Ok(cipher.registry.mac(mac_alg)?.sign(key, message)?)
}

fn encrypt_block(
    cipher: TransportCipher<'_>,
    data_alg: AlgorithmId,
    key: &KeyRef,
    iv: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, TransportCryptoError> {
    let allow = cipher.allow_insecure;
    let result = match data_alg {
        AlgorithmId::Aes128Ecb => legacy_algs::aes128_ecb_encrypt(allow, key, plaintext),
        AlgorithmId::Aes256Ecb => legacy_algs::aes256_ecb_encrypt(allow, key, plaintext),
        AlgorithmId::Sm4EcbPkcs7 => sm4_ecb_encrypt(allow, key, plaintext),
        AlgorithmId::DesCbcPkcs5 => legacy_algs::des_cbc_encrypt(allow, key, iv, plaintext),
        _ => match cipher.registry.sm4(data_alg) {
            Ok(sm4) => sm4.encrypt(key, iv, plaintext),
            Err(_) => cipher
                .registry
                .block_cipher(data_alg)?
                .encrypt(key, iv, plaintext),
        },
    };
    result.map_err(|err| match err {
        CryptoError::InvalidKey { .. } => TransportCryptoError::InvalidKeyLength,
        other => TransportCryptoError::Crypto(other),
    })
}

fn decrypt_block(
    cipher: TransportCipher<'_>,
    data_alg: AlgorithmId,
    key: &KeyRef,
    iv: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, TransportCryptoError> {
    let allow = cipher.allow_insecure;
    let result = match data_alg {
        AlgorithmId::Aes128Ecb => legacy_algs::aes128_ecb_decrypt(allow, key, ciphertext),
        AlgorithmId::Aes256Ecb => legacy_algs::aes256_ecb_decrypt(allow, key, ciphertext),
        AlgorithmId::Sm4EcbPkcs7 => sm4_ecb_decrypt(allow, key, ciphertext),
        AlgorithmId::DesCbcPkcs5 => legacy_algs::des_cbc_decrypt(allow, key, iv, ciphertext),
        _ => match cipher.registry.sm4(data_alg) {
            Ok(sm4) => sm4.decrypt(key, iv, ciphertext),
            Err(_) => cipher
                .registry
                .block_cipher(data_alg)?
                .decrypt(key, iv, ciphertext),
        },
    };
    result.map_err(map_block_error)
}

fn random_bytes(len: usize) -> Vec<u8> {
    (0..len).map(|_| rand::random::<u8>()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mazbri_crypto::profile::TransportMode;
    use mazbri_crypto::{SUITE_AES_256_GCM, SUITE_GM_SM4_HMAC_SM3, SUITE_TENANT_CHACHA20};

    fn registry() -> AlgorithmRegistry {
        AlgorithmRegistry::default_registry()
    }

    fn profile_for_suite(suite: &str) -> TenantTransportProfile {
        let mut profile =
            TenantTransportProfile::from_named_suite(suite, TransportMode::Full).unwrap();
        profile.require_signature = profile.mac_alg.is_some();
        profile
    }

    fn roundtrip(suite: &str, master_key: &[u8]) {
        let registry = registry();
        let profile = profile_for_suite(suite);
        profile.validate(&registry).unwrap();
        let plaintext = b"mazbri-transport-roundtrip";
        for direction in [
            EnvelopeDirection::ClientToGateway,
            EnvelopeDirection::GatewayToClient,
        ] {
            let sealed = seal_envelope(SealEnvelopeParams {
                profile: &profile,
                registry: &registry,
                master_key,
                direction,
                tenant_id: "tenant-1",
                http_path: "/api/v1/gateway",
                plaintext,
                timestamp: 1_710_000_000,
            })
            .unwrap();
            assert!(sealed.encrypted);
            assert!(!sealed.data_alg.contains('A'));
            let opened = open_envelope(
                &profile,
                &registry,
                master_key,
                direction,
                "tenant-1",
                "/api/v1/gateway",
                &sealed,
            )
            .unwrap();
            assert_eq!(opened, plaintext);
        }
    }

    #[test]
    fn roundtrip_aes_256_gcm_default_suite() {
        roundtrip(SUITE_AES_256_GCM, &[9u8; 32]);
    }

    #[test]
    fn roundtrip_chacha20_poly1305() {
        roundtrip(SUITE_TENANT_CHACHA20, &[3u8; 32]);
    }

    #[test]
    fn roundtrip_gm_sm4_hmac_sm3() {
        roundtrip(SUITE_GM_SM4_HMAC_SM3, &[5u8; 32]);
    }

    #[test]
    fn reflection_attack_across_directions_is_rejected() {
        let registry = registry();
        let secret = [0x5au8; 32];
        for suite in [SUITE_AES_256_GCM, SUITE_GM_SM4_HMAC_SM3] {
            let profile = profile_for_suite(suite);
            let c2g = seal_envelope(SealEnvelopeParams {
                profile: &profile,
                registry: &registry,
                master_key: &secret,
                direction: EnvelopeDirection::ClientToGateway,
                tenant_id: "tenant-reflect",
                http_path: "/api/v1/gateway",
                plaintext: b"request-body",
                timestamp: 1_710_000_000,
            })
            .expect("seal c2g");
            assert!(
                open_envelope(
                    &profile,
                    &registry,
                    &secret,
                    EnvelopeDirection::GatewayToClient,
                    "tenant-reflect",
                    "/api/v1/gateway",
                    &c2g,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn aead_aad_binds_metadata_fields() {
        let registry = registry();
        let profile = profile_for_suite(SUITE_AES_256_GCM);
        let key = [0x42u8; 32];
        let sealed = seal_envelope(SealEnvelopeParams {
            profile: &profile,
            registry: &registry,
            master_key: &key,
            direction: EnvelopeDirection::ClientToGateway,
            tenant_id: "tenant-1",
            http_path: "/api/v1/gateway",
            plaintext: b"secret-payload",
            timestamp: 1_710_000_000,
        })
        .expect("seal");

        let mut bad_ts = sealed.clone();
        bad_ts.timestamp += 1;
        assert!(matches!(
            open_envelope(
                &profile,
                &registry,
                &key,
                EnvelopeDirection::ClientToGateway,
                "tenant-1",
                "/api/v1/gateway",
                &bad_ts,
            ),
            Err(TransportCryptoError::DecryptFailed)
        ));

        let mut bad_nonce = sealed.clone();
        bad_nonce.nonce = generate_nonce_base64url();
        assert!(matches!(
            open_envelope(
                &profile,
                &registry,
                &key,
                EnvelopeDirection::ClientToGateway,
                "tenant-1",
                "/api/v1/gateway",
                &bad_nonce,
            ),
            Err(TransportCryptoError::DecryptFailed)
        ));

        assert!(matches!(
            open_envelope(
                &profile,
                &registry,
                &key,
                EnvelopeDirection::ClientToGateway,
                "tenant-other",
                "/api/v1/gateway",
                &sealed,
            ),
            Err(TransportCryptoError::DecryptFailed)
        ));
    }

    #[test]
    fn require_signature_without_mac_alg_rejected_on_both_seal_and_open() {
        let registry = registry();
        let mut profile = profile_for_suite(SUITE_AES_256_GCM);
        profile.require_signature = false;
        let key = [0x77u8; 32];
        let valid_aead = seal_envelope(SealEnvelopeParams {
            profile: &profile,
            registry: &registry,
            master_key: &key,
            direction: EnvelopeDirection::ClientToGateway,
            tenant_id: "tenant-1",
            http_path: "/api/v1/gateway",
            plaintext: b"hello",
            timestamp: 1_710_000_000,
        })
        .expect("seal aead");

        profile.require_signature = true;
        assert!(profile.validate(&registry).is_err());
        assert!(
            seal_envelope(SealEnvelopeParams {
                profile: &profile,
                registry: &registry,
                master_key: &key,
                direction: EnvelopeDirection::ClientToGateway,
                tenant_id: "tenant-1",
                http_path: "/api/v1/gateway",
                plaintext: b"hello",
                timestamp: 1_710_000_000,
            })
            .is_err()
        );
        assert!(
            open_envelope(
                &profile,
                &registry,
                &key,
                EnvelopeDirection::ClientToGateway,
                "tenant-1",
                "/api/v1/gateway",
                &valid_aead,
            )
            .is_err()
        );
    }

    fn custom_profile(
        data_alg: AlgorithmId,
        mac_alg: AlgorithmId,
        allow_insecure: bool,
    ) -> TenantTransportProfile {
        let mut profile = profile_for_suite(SUITE_AES_256_GCM);
        profile.suite = None;
        profile.data_alg = Some(data_alg);
        profile.mac_alg = Some(mac_alg);
        profile.require_signature = true;
        profile.allow_insecure = allow_insecure;
        profile
    }

    fn seal_with(
        profile: &TenantTransportProfile,
        secret: &[u8],
    ) -> Result<TransportEnvelope, TransportCryptoError> {
        let registry = registry();
        seal_envelope(SealEnvelopeParams {
            profile,
            registry: &registry,
            master_key: secret,
            direction: EnvelopeDirection::ClientToGateway,
            tenant_id: "tenant-legacy",
            http_path: "/api/v1/gateway",
            plaintext: b"legacy-roundtrip-payload-over-one-block",
            timestamp: 1_710_000_000,
        })
    }

    #[test]
    fn sm4_ecb_uses_zero_byte_iv_and_legacy_algorithms_roundtrip_when_allowed() {
        assert_eq!(iv_len_for(AlgorithmId::Sm4EcbPkcs7).unwrap(), 0);
        let secret = [0x2au8; 32];
        let cases = [
            (AlgorithmId::Aes256Ecb, AlgorithmId::HmacMd5),
            (AlgorithmId::Aes128Ecb, AlgorithmId::HmacSha256),
            (AlgorithmId::Sm4EcbPkcs7, AlgorithmId::HmacMd5),
            (AlgorithmId::DesCbcPkcs5, AlgorithmId::HmacSha256),
        ];
        let registry = registry();
        for (data_alg, mac_alg) in cases {
            let profile = custom_profile(data_alg, mac_alg, true);
            profile.validate(&registry).unwrap();
            let sealed = seal_with(&profile, &secret).unwrap();
            assert_eq!(sealed.data_alg, data_alg.as_str());
            if data_alg == AlgorithmId::Sm4EcbPkcs7 {
                assert_eq!(sealed.iv, "");
            }
            assert_eq!(
                STANDARD.decode(&sealed.iv).unwrap().len(),
                iv_len_for(data_alg).unwrap()
            );
            let opened = open_envelope(
                &profile,
                &registry,
                &secret,
                EnvelopeDirection::ClientToGateway,
                "tenant-legacy",
                "/api/v1/gateway",
                &sealed,
            )
            .unwrap();
            assert_eq!(opened, b"legacy-roundtrip-payload-over-one-block");

            let mut tampered = sealed.clone();
            tampered.timestamp += 1;
            assert!(matches!(
                open_envelope(
                    &profile,
                    &registry,
                    &secret,
                    EnvelopeDirection::ClientToGateway,
                    "tenant-legacy",
                    "/api/v1/gateway",
                    &tampered
                ),
                Err(TransportCryptoError::SignatureMismatch)
            ));
        }
    }

    #[test]
    fn legacy_algorithms_rejected_without_allow_insecure() {
        let secret = [0x2au8; 32];
        let profile = custom_profile(AlgorithmId::DesCbcPkcs5, AlgorithmId::HmacSha256, false);
        assert!(seal_with(&profile, &secret).is_err());
        let registry = registry();
        let strict = TransportCipher::strict(&registry);
        assert!(
            encrypt_with_alg(strict, AlgorithmId::Aes128Ecb, &secret[..16], b"x", b"").is_err()
        );
        assert!(sign_payload(strict, AlgorithmId::HmacMd5, &secret, "x").is_err());
        let allowed = TransportCipher {
            registry: &registry,
            allow_insecure: true,
        };
        let tag = sign_payload(allowed, AlgorithmId::HmacMd5, &secret, "x").unwrap();
        assert!(
            verify_payload_signature(strict, AlgorithmId::HmacMd5, &secret, "x", &tag).is_err()
        );
        verify_payload_signature(allowed, AlgorithmId::HmacMd5, &secret, "x", &tag).unwrap();
    }

    #[test]
    fn rejects_uppercase_algorithm_id() {
        let registry = registry();
        let profile = profile_for_suite(SUITE_AES_256_GCM);
        let envelope = TransportEnvelope {
            encrypted: true,
            data_alg: "AES-256-GCM".into(),
            mac_alg: None,
            timestamp: 1,
            nonce: "n".into(),
            iv: String::new(),
            ciphertext: String::new(),
            tag: String::new(),
            signature: String::new(),
        };
        assert!(validate_transport_algorithms(&envelope, &profile, &registry).is_err());
    }

    #[test]
    fn default_suite_resolves_aes_256_gcm() {
        assert_eq!(default_data_alg(), AlgorithmId::Aes256Gcm);
        assert_eq!(default_suite(), SUITE_AES_256_GCM);
    }

    #[test]
    fn transport_key_material_matches_hkdf_for_all_algorithms_and_roundtrips_with_legacy_api() {
        let master_key = [0x6du8; 32];
        let tenant_id = "11111111-1111-1111-1111-111111111111";
        let material = TransportKeyMaterial::derive(&master_key, tenant_id).expect("derive");

        let transport_algs = [
            AlgorithmId::Aes128Gcm,
            AlgorithmId::Aes192Gcm,
            AlgorithmId::Aes256Gcm,
            AlgorithmId::Chacha20Poly1305,
            AlgorithmId::Aes128Cbc,
            AlgorithmId::Aes256Cbc,
            AlgorithmId::Aes128Ctr,
            AlgorithmId::Aes256Ctr,
            AlgorithmId::Aes128Cfb,
            AlgorithmId::Aes256Cfb,
            AlgorithmId::Sm4CbcPkcs7,
            AlgorithmId::Sm4Ctr,
            AlgorithmId::Aes128Ecb,
            AlgorithmId::Aes256Ecb,
            AlgorithmId::Sm4EcbPkcs7,
            AlgorithmId::DesCbcPkcs5,
        ];
        for dir in [
            EnvelopeDirection::ClientToGateway,
            EnvelopeDirection::GatewayToClient,
        ] {
            let expected_mac =
                derive_transport_mac_key(&master_key, tenant_id, dir).expect("derive mac");
            assert_eq!(material.mac_key(dir), expected_mac.as_slice());
            for alg in transport_algs {
                let expected_enc =
                    derive_transport_enc_key(&master_key, tenant_id, dir, alg).expect("derive enc");
                assert_eq!(
                    material.enc_key(dir, alg).expect("enc slice"),
                    expected_enc.as_slice()
                );
            }
        }

        // Cross-check seal_envelope_with_keys <-> open_envelope and seal_envelope <-> open_envelope_with_keys.
        let reg = registry();
        let profile = custom_profile(AlgorithmId::Aes256Cbc, AlgorithmId::HmacSha256, false);
        profile.validate(&reg).expect("valid profile");
        let plaintext = br#"{"fast":"path"}"#;
        let sealed_fast = seal_envelope_with_keys(SealEnvelopeWithKeysParams {
            profile: &profile,
            data_alg: AlgorithmId::Aes256Cbc,
            mac_alg: Some(AlgorithmId::HmacSha256),
            registry: &reg,
            enc_key: material
                .enc_key(EnvelopeDirection::GatewayToClient, AlgorithmId::Aes256Cbc)
                .unwrap(),
            mac_key: Some(material.mac_key(EnvelopeDirection::GatewayToClient)),
            direction: EnvelopeDirection::GatewayToClient,
            tenant_id,
            http_path: "/api/v1/gateway",
            plaintext,
            timestamp: 1_710_000_001,
        })
        .expect("seal fast");
        let opened_std = open_envelope(
            &profile,
            &reg,
            &master_key,
            EnvelopeDirection::GatewayToClient,
            tenant_id,
            "/api/v1/gateway",
            &sealed_fast,
        )
        .expect("open std");
        assert_eq!(opened_std, plaintext);

        let sealed_std = seal_envelope(SealEnvelopeParams {
            profile: &profile,
            registry: &reg,
            master_key: &master_key,
            direction: EnvelopeDirection::ClientToGateway,
            tenant_id,
            http_path: "/api/v1/gateway",
            plaintext,
            timestamp: 1_710_000_002,
        })
        .expect("seal std");
        let opened_fast = open_envelope_with_keys(OpenEnvelopeWithKeysParams {
            profile: &profile,
            data_alg: AlgorithmId::Aes256Cbc,
            mac_alg: Some(AlgorithmId::HmacSha256),
            registry: &reg,
            enc_key: material
                .enc_key(EnvelopeDirection::ClientToGateway, AlgorithmId::Aes256Cbc)
                .unwrap(),
            mac_key: Some(material.mac_key(EnvelopeDirection::ClientToGateway)),
            direction: EnvelopeDirection::ClientToGateway,
            tenant_id,
            http_path: "/api/v1/gateway",
            envelope: &sealed_std,
        })
        .expect("open fast");
        assert_eq!(opened_fast, plaintext);
    }
}
