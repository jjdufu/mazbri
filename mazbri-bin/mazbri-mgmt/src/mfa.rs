use crate::config::MfaConfig;
use argon2::{PasswordHasher, PasswordVerifier};
use base32::{Alphabet, decode as base32_decode, encode as base32_encode};
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use mazbri_core::num::SaturatingFrom;
use mazbri_crypto::aead::AEAD_NONCE_LEN;
use mazbri_crypto::{AeadAlgorithm, AeadSeal, KeyPurpose, KeyRef};
use moka::future::Cache;
use rand::RngExt;
use rand::TryRng;
use rand::rngs::SysRng;
use sha1::Sha1;
use sha2::Sha256;
use sqlx::{PgPool, Row};
use std::sync::Arc;
use std::time::Duration;
use subtle::ConstantTimeEq;
use thiserror::Error;
use tracing::{debug, info, warn};
use zeroize::{Zeroize, Zeroizing};
#[derive(Debug, Error)]
pub enum MfaError {
    #[error(transparent)]
    Core(#[from] mazbri_core::CoreError),
    #[error("MFA not enabled for user")]
    NotEnabled,
    #[error("Invalid TOTP code")]
    InvalidCode,
    #[error("MFA is locked, try again later")]
    Locked,
    #[error("No backup codes remaining")]
    NoBackupCodes,
    #[error("Encryption key not configured")]
    EncryptionKeyMissing,
    #[error("Encryption error: {0}")]
    Encryption(String),
    #[error("Invalid secret format")]
    InvalidSecret,
    #[error("HKDF derivation error: {0}")]
    Derivation(String),
}
impl From<sqlx::Error> for MfaError {
    fn from(e: sqlx::Error) -> Self {
        Self::Core(mazbri_core::CoreError::from(e))
    }
}
impl mazbri_core::ErrorResponse for MfaError {
    fn status_code(&self) -> axum::http::StatusCode {
        match self {
            Self::Core(e) => e.status_code(),
            Self::NotEnabled
            | Self::InvalidCode
            | Self::Locked
            | Self::NoBackupCodes
            | Self::InvalidSecret => axum::http::StatusCode::BAD_REQUEST,
            Self::EncryptionKeyMissing | Self::Encryption(_) | Self::Derivation(_) => {
                axum::http::StatusCode::INTERNAL_SERVER_ERROR
            }
        }
    }
    fn error_code(&self) -> &'static str {
        match self {
            Self::Core(e) => e.error_code(),
            Self::NotEnabled
            | Self::InvalidCode
            | Self::Locked
            | Self::NoBackupCodes
            | Self::InvalidSecret => mazbri_core::error_codes::VALIDATION_ERROR,
            Self::EncryptionKeyMissing => mazbri_core::error_codes::CONFIG_ERROR,
            Self::Encryption(_) | Self::Derivation(_) => mazbri_core::error_codes::INTERNAL_ERROR,
        }
    }
    fn detail(&self) -> Option<String> {
        match self {
            Self::Core(e) => e.detail(),
            _ => Some(self.to_string()),
        }
    }
    fn safe_message(&self) -> String {
        match self {
            Self::Core(e) => e.safe_message(),
            Self::EncryptionKeyMissing => "MFA 服务未正确配置".to_string(),
            Self::Encryption(_) | Self::Derivation(_) => "加密操作失败".to_string(),
            _ => self.detail().unwrap_or_else(|| self.title()),
        }
    }
}
impl axum::response::IntoResponse for MfaError {
    fn into_response(self) -> axum::response::Response {
        mazbri_core::ErrorResponse::into_response(self)
    }
}
#[derive(Debug, Clone)]
pub struct MfaKeyMaterial {
    pub master_key: String,
    pub salt: String,
    pub context: String,
}
#[derive(Debug)]
pub struct MfaSecret(Zeroizing<Vec<u8>>);
impl MfaSecret {
    #[must_use]
    pub fn new(data: Vec<u8>) -> Self {
        Self(Zeroizing::new(data))
    }
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}
impl Zeroize for MfaSecret {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}
pub struct MfaKeyManager {
    pool: Arc<PgPool>,
    cached_key: Option<Zeroizing<[u8; 32]>>,
    cached_hash: Option<String>,
}
impl MfaKeyManager {
    #[must_use]
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self {
            pool,
            cached_key: None,
            cached_hash: None,
        }
    }
    async fn fetch_key_material(&self) -> Result<MfaKeyMaterial, MfaError> {
        let query = r"
            SELECT key, value
            FROM system_settings
            WHERE key IN ('mfa_master_key', 'mfa_salt', 'mfa_context')
        ";
        let rows = sqlx::query(query).fetch_all(&*self.pool).await?;
        let mut master_key = None;
        let mut salt = None;
        let mut context = None;
        for row in rows {
            let key: String = row.get("key");
            let value: serde_json::Value = row.get("value");
            match key.as_str() {
                "mfa_master_key" => {
                    master_key = value.as_str().map(std::string::ToString::to_string);
                }
                "mfa_salt" => {
                    salt = value.as_str().map(std::string::ToString::to_string);
                }
                "mfa_context" => {
                    context = value.as_str().map(std::string::ToString::to_string);
                }
                _ => {}
            }
        }
        let master_key = master_key.ok_or(MfaError::EncryptionKeyMissing)?;
        let salt = salt.ok_or(MfaError::EncryptionKeyMissing)?;
        let context = context.unwrap_or_else(|| "mazbri-mfa-v1".to_string());
        Ok(MfaKeyMaterial {
            master_key,
            salt,
            context,
        })
    }
    fn derive_key(material: &MfaKeyMaterial) -> Result<Zeroizing<[u8; 32]>, MfaError> {
        let master_key = hex::decode(&material.master_key)
            .map_err(|e| MfaError::Encryption(format!("Invalid master key hex: {e}")))?;
        let salt = hex::decode(&material.salt)
            .map_err(|e| MfaError::Encryption(format!("Invalid salt hex: {e}")))?;
        let hkdf = Hkdf::<Sha256>::new(Some(&salt), &master_key);
        let mut derived_key = Zeroizing::new([0u8; 32]);
        hkdf.expand(material.context.as_bytes(), &mut *derived_key)
            .map_err(|e| MfaError::Derivation(format!("HKDF expand failed: {e}")))?;
        Ok(derived_key)
    }
    fn material_hash(material: &MfaKeyMaterial) -> String {
        format!(
            "{}:{}:{}",
            material.master_key, material.salt, material.context
        )
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get_encryption_key(&mut self) -> Result<Zeroizing<[u8; 32]>, MfaError> {
        let material = self.fetch_key_material().await?;
        let current_hash = Self::material_hash(&material);
        if let (Some(cached), Some(cached_hash)) = (&self.cached_key, &self.cached_hash)
            && cached_hash == &current_hash
        {
            debug!("Using cached MFA encryption key");
            return Ok(Zeroizing::new(**cached));
        }
        info!("Deriving new MFA encryption key from database key material");
        let key = Self::derive_key(&material)?;
        self.cached_key = Some(Zeroizing::new(*key));
        self.cached_hash = Some(current_hash);
        Ok(key)
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn rotate_salt(&self) -> Result<String, MfaError> {
        let mut new_salt = [0u8; 32];
        SysRng
            .try_fill_bytes(&mut new_salt)
            .map_err(|e| MfaError::Encryption(format!("system rng: {e}")))?;
        let new_salt_hex = hex::encode(new_salt);
        let query = r"
            UPDATE system_settings
            SET value = $1, updated_at = NOW()
            WHERE key = 'mfa_salt'
        ";
        sqlx::query(query)
            .bind(serde_json::json!(new_salt_hex))
            .execute(&*self.pool)
            .await?;
        info!("MFA salt rotated successfully");
        warn!("All existing MFA secrets are now unreadable");
        Ok(new_salt_hex)
    }
}
pub struct MfaService {
    config: MfaConfig,
    encryption_key: Zeroizing<[u8; 32]>,
}
impl MfaService {
    #[must_use]
    pub fn new(config: MfaConfig, encryption_key: Zeroizing<[u8; 32]>) -> Self {
        Self {
            config,
            encryption_key,
        }
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn from_database(mut config: MfaConfig, pool: Arc<PgPool>) -> Result<Self, MfaError> {
        let mut key_manager = MfaKeyManager::new(pool.clone());
        let encryption_key = key_manager.get_encryption_key().await?;
        let settings_query = r"
            SELECT totp_issuer, totp_digits, totp_period, backup_codes_count
            FROM mfa_settings
            WHERE id = '00000000-0000-0000-0000-000000000102'
        ";
        match sqlx::query(settings_query).fetch_optional(&*pool).await {
            Ok(Some(row)) => {
                if let Some(issuer) = row.get::<Option<String>, _>("totp_issuer") {
                    config.issuer = issuer;
                }
                if let Some(digits) = row.get::<Option<i32>, _>("totp_digits") {
                    config.digits = u32::saturating_from(digits);
                }
                if let Some(period) = row.get::<Option<i32>, _>("totp_period") {
                    config.period = u64::saturating_from(period);
                }
                if let Some(count) = row.get::<Option<i32>, _>("backup_codes_count") {
                    config.backup_codes_count = usize::saturating_from(count);
                }
                info!(
                    "Loaded MFA settings from database: issuer={}, digits={}, period={}, backup_codes_count={}",
                    config.issuer, config.digits, config.period, config.backup_codes_count
                );
            }
            Ok(None) => {
                info!("No MFA settings found in database, using config file defaults");
            }
            Err(error) => {
                warn!("Failed to load MFA settings from database: {error}");
                return Err(MfaError::from(error));
            }
        }
        Ok(Self::new(config, encryption_key))
    }
    #[must_use]
    pub fn generate_secret(&self) -> String {
        let mut secret = [0u8; 20];
        rand::fill(&mut secret);
        base32_encode(Alphabet::Rfc4648 { padding: false }, &secret)
    }
    #[must_use]
    pub fn generate_qr_code_url(&self, secret: &str, username: &str) -> String {
        self.generate_qr_code_url_with_issuer(secret, username, None)
    }
    #[must_use]
    pub fn generate_qr_code_url_with_issuer(
        &self,
        secret: &str,
        username: &str,
        issuer_override: Option<&str>,
    ) -> String {
        let raw_issuer = issuer_override
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or(&self.config.issuer);
        let issuer = urlencoding::encode(raw_issuer);
        let account_name = format!("{raw_issuer}:{username}");
        let account = urlencoding::encode(&account_name);
        format!(
            "otpauth://totp/{}?secret={}&issuer={}&digits={}&period={}",
            account, secret, issuer, self.config.digits, self.config.period
        )
    }
    /// 校验 TOTP。命中时返回步长起始 Unix 秒（窗口内多个命中取最晚的一个）。
    ///
    /// 只使用配置的 `period`，不回退 30 秒。位数必须严格相等且为 ASCII 数字，
    /// 按字符串常量时间比较，不把验证码解析成整数。
    #[must_use]
    pub fn verify_totp_step(&self, secret: &str, code: &str) -> Option<i64> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.verify_totp_step_at(secret, code, now)
    }

    #[must_use]
    pub fn verify_totp_step_at(&self, secret: &str, code: &str, now_secs: u64) -> Option<i64> {
        let digits = usize::try_from(self.config.digits).ok()?;
        if self.config.period == 0
            || code.len() != digits
            || !code.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let Some(secret_bytes) = base32_decode(Alphabet::Rfc4648 { padding: false }, secret) else {
            warn!("Failed to decode base32 TOTP secret");
            return None;
        };
        let current_step = i64::saturating_from(now_secs / self.config.period);
        let window = i64::saturating_from(self.config.window);
        let mut latest: Option<i64> = None;
        for offset in -window..=window {
            let step = current_step + offset;
            if step < 0 {
                continue;
            }
            let step_start = step.saturating_mul(i64::saturating_from(self.config.period));
            let expected = totp_sha1(
                self.config.period,
                self.config.digits,
                &secret_bytes,
                u64::saturating_from(step_start),
            )?;
            if expected.len() == code.len()
                && bool::from(expected.as_bytes().ct_eq(code.as_bytes()))
            {
                latest = Some(latest.map_or(step_start, |prev| prev.max(step_start)));
            }
        }
        if latest.is_some() {
            debug!("TOTP verification matched a configured step");
        }
        latest
    }
    #[must_use]
    pub fn generate_backup_codes(&self) -> Vec<String> {
        let mut codes = Vec::with_capacity(self.config.backup_codes_count);
        let mut rng = rand::rng();
        for _ in 0..self.config.backup_codes_count {
            let code: String = (0..8)
                .map(|_| {
                    const CHARSET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
                    let idx = rng.random_range(0..CHARSET.len());
                    CHARSET[idx] as char
                })
                .collect();
            codes.push(code);
        }
        codes
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn hash_backup_code(&self, code: &str) -> Result<String, MfaError> {
        let argon2 = argon2::Argon2::default();
        argon2
            .hash_password(code.as_bytes())
            .map(|hash| hash.to_string())
            .map_err(|e| MfaError::Encryption(format!("Failed to hash backup code: {e}")))
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn verify_backup_code(
        &self,
        code: &str,
        hashed_codes: &[String],
    ) -> Result<Option<usize>, MfaError> {
        let mut found_idx: Option<usize> = None;
        for (idx, hashed) in hashed_codes.iter().enumerate() {
            if let Ok(parsed) = argon2::PasswordHash::new(hashed)
                && argon2::Argon2::default()
                    .verify_password(code.as_bytes(), &parsed)
                    .is_ok()
            {
                found_idx = Some(idx);
            }
        }
        Ok(found_idx)
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn encrypt_secret(&self, secret: &str) -> Result<String, MfaError> {
        let key_ref = KeyRef::raw(KeyPurpose::DataEncryption, self.encryption_key.to_vec());
        let mut nonce_bytes = [0u8; AEAD_NONCE_LEN];
        SysRng
            .try_fill_bytes(&mut nonce_bytes)
            .map_err(|e| MfaError::Encryption(format!("system rng: {e}")))?;
        let packed = AeadAlgorithm::Aes256Gcm
            .seal(&key_ref, &nonce_bytes, b"", secret.as_bytes())
            .map_err(|e| MfaError::Encryption(format!("Encryption failed: {e}")))?;
        let mut result = Vec::with_capacity(AEAD_NONCE_LEN + packed.len());
        result.extend_from_slice(&nonce_bytes);
        result.extend_from_slice(&packed);
        Ok(hex::encode(result))
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub fn decrypt_secret(&self, encrypted_secret: &str) -> Result<String, MfaError> {
        let encrypted_bytes = hex::decode(encrypted_secret)
            .map_err(|e| MfaError::Encryption(format!("Invalid hex encoding: {e}")))?;
        if encrypted_bytes.len() < AEAD_NONCE_LEN {
            return Err(MfaError::Encryption("Encrypted data too short".into()));
        }
        let (nonce_bytes, ciphertext) = encrypted_bytes.split_at(AEAD_NONCE_LEN);
        let key_ref = KeyRef::raw(KeyPurpose::DataEncryption, self.encryption_key.to_vec());
        let plaintext = AeadAlgorithm::Aes256Gcm
            .open(&key_ref, nonce_bytes, b"", ciphertext)
            .map_err(|e| MfaError::Encryption(format!("Decryption failed: {e}")))?;
        String::from_utf8(plaintext)
            .map_err(|e| MfaError::Encryption(format!("Invalid UTF-8: {e}")))
    }
    /// 锁定只认 `locked_until > now`。次数已满但截止时间为空不算锁定。
    #[must_use]
    pub fn is_locked(
        locked_until: Option<chrono::DateTime<chrono::Utc>>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        locked_until.is_some_and(|until| until > now)
    }
    #[must_use]
    pub fn config(&self) -> &MfaConfig {
        &self.config
    }
}
pub struct MfaServiceCache {
    cache: Cache<(), Arc<MfaService>>,
    db: Arc<PgPool>,
    config: MfaConfig,
}
impl MfaServiceCache {
    #[must_use]
    pub fn new(db: Arc<PgPool>, config: MfaConfig) -> Self {
        Self {
            cache: Cache::builder()
                .time_to_live(Duration::from_secs(600))
                .build(),
            db,
            config,
        }
    }
    /// # Errors
    ///
    /// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
    pub async fn get(&self) -> Result<Arc<MfaService>, MfaError> {
        self.cache
            .try_get_with((), async {
                MfaService::from_database(self.config.clone(), self.db.clone())
                    .await
                    .map(Arc::new)
            })
            .await
            .map_err(|e| {
                Arc::try_unwrap(e).unwrap_or_else(|arc| MfaError::Encryption(format!("{arc}")))
            })
    }
    pub async fn invalidate(&self) {
        self.cache.invalidate(&()).await;
    }
}

/// 失败计数更新后的剩余次数。锁触发时调用方应改报锁定，而不是把剩余次数当成功提示。
#[must_use]
pub fn attempts_remaining(max_attempts: i32, attempts: i32) -> i32 {
    max_attempts.saturating_sub(attempts).max(0)
}

/// 与 `record_mfa_failure` 的 SQL 同一规则：锁已过期时下一次失败从 0 起算。
#[must_use]
pub fn next_attempt_base(attempts: i32, locked_until_unix: Option<i64>, now_unix: i64) -> i32 {
    match locked_until_unix {
        Some(until) if until <= now_unix => 0,
        _ => attempts,
    }
}

/// RFC 6238 TOTP（HMAC-SHA1，RFC 4226 动态截断），与原 `totp_lite::totp_custom::<Sha1>` 输出一致：
/// 计数器 = `time / period`（8 字节大端），结果左补零到 `digits` 位。
/// `period` 为 0 或 `digits` 过大时返回 `None`。
fn totp_sha1(period: u64, digits: u32, secret: &[u8], time: u64) -> Option<String> {
    let counter = time.checked_div(period)?;
    let modulus = 10_u64.checked_pow(digits)?;
    let mut mac = <Hmac<Sha1> as KeyInit>::new_from_slice(secret).ok()?;
    mac.update(&counter.to_be_bytes());
    let tag = mac.finalize().into_bytes();
    let offset = usize::from(tag[tag.len() - 1] & 0x0f);
    let bin = u32::from_be_bytes([
        tag[offset],
        tag[offset + 1],
        tag[offset + 2],
        tag[offset + 3],
    ]) & 0x7fff_ffff;
    let width = usize::try_from(digits).ok()?;
    Some(format!("{:0width$}", u64::from(bin) % modulus))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base32::Alphabet;

    fn service(digits: u32, period: u64, window: u64) -> MfaService {
        let config = MfaConfig {
            digits,
            period,
            window,
            ..MfaConfig::default()
        };
        MfaService::new(config, Zeroizing::new([7u8; 32]))
    }

    fn secret() -> String {
        base32_encode(
            Alphabet::Rfc4648 { padding: false },
            b"12345678901234567890",
        )
    }

    fn code_at(period: u64, digits: u32, step_start: u64) -> String {
        let bytes = base32_decode(Alphabet::Rfc4648 { padding: false }, &secret()).expect("secret");
        totp_sha1(period, digits, &bytes, step_start).expect("totp")
    }

    /// RFC 6238 附录 B 的 SHA-1 向量（8 位）及其 6 位截断。
    #[test]
    fn totp_sha1_matches_rfc6238_vectors() {
        for (t, code8) in [
            (59_u64, "94287082"),
            (1_111_111_109, "07081804"),
            (1_111_111_111, "14050471"),
            (1_234_567_890, "89005924"),
            (2_000_000_000, "69279037"),
            (20_000_000_000, "65353130"),
        ] {
            assert_eq!(code_at(30, 8, t), code8, "t={t}");
            assert_eq!(code_at(30, 6, t), code8[2..], "t={t}");
        }
    }

    /// 金标准由 hkdf 0.12 / sha2 0.10 生成；与 cert-service 配置中心派生同源同值，
    /// 升级后 MFA 种子加密密钥派生必须不变（否则库里已有 TOTP 种子无法解密）。
    #[test]
    fn derive_key_matches_pre_upgrade_golden() {
        let material = MfaKeyMaterial {
            master_key: "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"
                .to_owned(),
            salt: "0102030405060708090a0b0c0d0e0f10".to_owned(),
            context: "mazbri-mfa-v1".to_owned(),
        };
        let key = MfaKeyManager::derive_key(&material).expect("derive");
        assert_eq!(
            hex::encode(key.as_slice()),
            "ad50b98e42ba9971258d977c1c71c90110ee34ecc8e33f925d72d856332af9b3"
        );
    }

    #[test]
    fn accepts_current_step_and_returns_step_start() {
        let period = 30;
        let now = 1_700_000_030;
        let step_start = (now / period) * period;
        let code = code_at(period, 6, step_start);
        assert_eq!(
            service(6, period, 1).verify_totp_step_at(&secret(), &code, now),
            Some(i64::try_from(step_start).expect("step"))
        );
    }

    #[test]
    fn window_edges_accept_and_outside_rejects() {
        let period = 30;
        let now = 1_700_000_000;
        let current = (now / period) * period;
        let svc = service(6, period, 1);
        let earlier = current - period;
        let later = current + period;
        let outside = current - (2 * period);
        assert_eq!(
            svc.verify_totp_step_at(&secret(), &code_at(period, 6, earlier), now),
            Some(i64::try_from(earlier).expect("step"))
        );
        assert_eq!(
            svc.verify_totp_step_at(&secret(), &code_at(period, 6, later), now),
            Some(i64::try_from(later).expect("step"))
        );
        assert_eq!(
            svc.verify_totp_step_at(&secret(), &code_at(period, 6, outside), now),
            None
        );
    }

    #[test]
    fn rejects_non_digit_short_and_numeric_padding() {
        let period = 30;
        let now = 1_700_000_000;
        let step_start = (now / period) * period;
        let code = code_at(period, 6, step_start);
        let svc = service(6, period, 0);
        assert_eq!(
            svc.verify_totp_step_at(&secret(), &code, now),
            Some(i64::try_from(step_start).expect("step"))
        );
        for bad in [
            "+123456",
            "12345",
            "1234567",
            "12 456",
            "12345a",
            "１２３４５６",
            "",
        ] {
            assert_eq!(svc.verify_totp_step_at(&secret(), bad, now), None, "{bad}");
        }
        let padded = format!("0{code}");
        assert_eq!(svc.verify_totp_step_at(&secret(), &padded, now), None);
    }

    #[test]
    fn eight_digit_config_rejects_six_digit_code() {
        let period = 30;
        let now = 1_700_000_000;
        let step_start = (now / period) * period;
        let six = code_at(period, 6, step_start);
        assert_eq!(
            service(8, period, 1).verify_totp_step_at(&secret(), &six, now),
            None
        );
        let eight = code_at(period, 8, step_start);
        assert_eq!(
            service(8, period, 1).verify_totp_step_at(&secret(), &eight, now),
            Some(i64::try_from(step_start).expect("step"))
        );
    }

    #[test]
    fn configured_period_does_not_fall_back_to_thirty_seconds() {
        let now = 1_700_000_060;
        let thirty = (now / 30) * 30;
        let code = code_at(30, 6, thirty);
        let sixty_start = (now / 60) * 60;
        let sixty_code = code_at(60, 6, sixty_start);
        if code != sixty_code {
            assert_eq!(
                service(6, 60, 1).verify_totp_step_at(&secret(), &code, now),
                None
            );
        }
        assert_eq!(
            service(6, 60, 1).verify_totp_step_at(&secret(), &sixty_code, now),
            Some(i64::try_from(sixty_start).expect("step"))
        );
    }

    #[test]
    fn multiple_hits_return_the_latest_step() {
        let period = 30_u64;
        let svc = service(1, period, 5);
        let now = (0..20_000_u64).find_map(|offset| {
            let now = 1_700_000_000 + offset * period;
            let current = (now / period) * period;
            let early = code_at(period, 1, current);
            let late = code_at(period, 1, current + period);
            (early == late).then_some((now, current + period, early))
        });
        let (now, latest, code) = now.expect("1-digit TOTP collides inside the window");
        assert_eq!(
            svc.verify_totp_step_at(&secret(), &code, now),
            Some(i64::try_from(latest).expect("step"))
        );
    }

    #[test]
    fn expired_lock_restarts_attempt_count() {
        let now = 1_000;
        assert_eq!(next_attempt_base(5, Some(now), now), 0);
        assert_eq!(next_attempt_base(5, Some(now - 1), now), 0);
        assert_eq!(next_attempt_base(2, Some(now + 1), now), 2);
        assert_eq!(next_attempt_base(2, None, now), 2);
        let restarted = next_attempt_base(5, Some(now - 1), now) + 1;
        assert_eq!(attempts_remaining(5, restarted), 4);
        assert!(restarted < 5);
    }

    #[test]
    fn qr_code_url_supports_issuer_override() {
        let svc = service(6, 30, 1);
        let default_uri = svc.generate_qr_code_url("JBSWY3DPEHPK3PXP", "alice");
        assert!(default_uri.contains("issuer=Mazbri"));
        let custom_uri =
            svc.generate_qr_code_url_with_issuer("JBSWY3DPEHPK3PXP", "alice", Some("Mazbri Ops"));
        assert!(custom_uri.contains("otpauth://totp/Mazbri%20Ops%3Aalice?"));
        assert!(custom_uri.contains("&issuer=Mazbri%20Ops&"));
    }

    #[test]
    fn lock_requires_future_deadline() {
        let now = chrono::Utc::now();
        assert!(!MfaService::is_locked(None, now));
        assert!(!MfaService::is_locked(Some(now), now));
        assert!(MfaService::is_locked(
            Some(now + chrono::Duration::seconds(1)),
            now
        ));
    }
}
