//! 跨服务操作人声明（`x-mazbri-actor` 请求头）。
//!
//! mgmt 使用 v2 HMAC-SHA256 签名（密钥由主令牌经 HKDF-SHA256 派生），cert 使用主令牌
//! （含轮换期上一代主令牌）验签。
//!
//! 格式：
//! - v2：`v2.<base64url(JSON claims)>.<base64url(HMAC-SHA256)>`，签名覆盖 `v2.<claims>`
//!
//! 声明绑定受众（`aud`）、HTTP 方法（`htm`）与路径+查询（`htu`），有效期不超过
//! [`MAX_TTL_SECS`]，并带一次性 `jti`，验签方在有效期内拒绝重放。

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use zeroize::{Zeroize, Zeroizing};

/// 请求头名称。
pub const ACTOR_HEADER: &str = "x-mazbri-actor";
/// cert 服务的受众标识。
pub const AUDIENCE_CERT: &str = "mazbri-cert";
/// mgmt 作为签发方的标识。
pub const ISSUER_MGMT: &str = "mazbri-mgmt";
/// 声明最长有效期（秒）。
pub const MAX_TTL_SECS: i64 = 60;
/// 验签方允许的时钟偏差（秒）。
pub const CLOCK_SKEW_SECS: i64 = 5;
const V2_PREFIX: &str = "v2.";
/// 重放缓存上限；超过后先清理过期项，仍超限则拒绝（防内存膨胀）。
const REPLAY_CACHE_LIMIT: usize = 100_000;
const MAX_TOKEN_LEN: usize = 4096;
const HMAC_LEN: usize = 32;

type HmacSha256 = Hmac<Sha256>;

/// 操作人声明内容。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActorClaims {
    pub iss: String,
    pub aud: String,
    /// 管理员 ID。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub: Option<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub iat: i64,
    pub exp: i64,
    pub htm: String,
    pub htu: String,
    pub jti: String,
    /// 发起请求的 request id（与 mgmt 审计行关联）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rid: Option<String>,
    /// 最终用户 IP（mgmt 侧解析）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
}

/// 签名所需的操作人信息。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActorIdentity {
    pub user_id: Option<uuid::Uuid>,
    pub username: Option<String>,
    pub role: Option<String>,
    pub request_id: Option<String>,
    pub ip: Option<String>,
}

/// 验签失败原因；`as_str()` 写入审计 `failure_reason`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ActorError {
    #[error("actor header missing")]
    Missing,
    #[error("actor header malformed")]
    Malformed,
    #[error("actor signature invalid")]
    BadSignature,
    #[error("actor audience mismatch")]
    Audience,
    #[error("actor header expired")]
    Expired,
    #[error("actor header issued in the future")]
    NotYetValid,
    #[error("actor header lifetime too long")]
    LifetimeTooLong,
    #[error("actor header method mismatch")]
    Method,
    #[error("actor header path mismatch")]
    Path,
    #[error("actor header replayed")]
    Replayed,
}

impl ActorError {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "actor_missing",
            Self::Malformed => "actor_malformed",
            Self::BadSignature => "actor_bad_signature",
            Self::Audience => "actor_audience",
            Self::Expired => "actor_expired",
            Self::NotYetValid => "actor_not_yet_valid",
            Self::LifetimeTooLong => "actor_lifetime_too_long",
            Self::Method => "actor_method_mismatch",
            Self::Path => "actor_path_mismatch",
            Self::Replayed => "actor_replayed",
        }
    }
}

/// v2 HMAC 密钥：HKDF-SHA256(ikm = master, salt = `mazbri-actor`, info = `x-mazbri-actor/v2`, L = 32)。
///
/// `Hkdf::new` 的参数顺序是 salt 在前、ikm 在后。
///
/// # Panics
///
/// HKDF-SHA256 展开 32 字节不会失败。若实现违反 RFC 5869 的长度上限则 panic。
#[must_use]
pub fn actor_hmac_key(master: &str) -> Zeroizing<[u8; 32]> {
    let hk = Hkdf::<Sha256>::new(Some(b"mazbri-actor"), master.as_bytes());
    let mut okm = [0u8; 32];
    // 32 字节远小于 HKDF-SHA256 的 255*32 上限，展开不会失败。
    hk.expand(b"x-mazbri-actor/v2", &mut okm)
        .expect("HKDF-SHA256 expand of 32 bytes");
    let key = Zeroizing::new(okm);
    okm.zeroize();
    key
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

/// mgmt 侧签名器（v2 HMAC-SHA256）。
pub struct ActorSigner {
    key: Zeroizing<[u8; 32]>,
    issuer: String,
    ttl_secs: i64,
}

impl std::fmt::Debug for ActorSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActorSigner")
            .field("key", &"Hmac")
            .field("issuer", &self.issuer)
            .field("ttl_secs", &self.ttl_secs)
            .finish_non_exhaustive()
    }
}

impl ActorSigner {
    /// 用主令牌构造 v2 HMAC 签名器。有效期默认 30 秒，可用 [`Self::with_ttl_secs`] 调整。
    #[must_use]
    pub fn hmac_v2(master: &str, issuer: &str) -> Self {
        Self {
            key: actor_hmac_key(master),
            issuer: issuer.to_string(),
            ttl_secs: 30,
        }
    }

    /// 设置签发有效期（截断到 1..=[`MAX_TTL_SECS`]）。
    #[must_use]
    pub fn with_ttl_secs(mut self, ttl_secs: i64) -> Self {
        self.ttl_secs = ttl_secs.clamp(1, MAX_TTL_SECS);
        self
    }

    /// 为一次出站请求签发声明。`path_and_query` 必须与下游看到的 URI 一致。
    #[must_use]
    pub fn sign(
        &self,
        audience: &str,
        actor: &ActorIdentity,
        method: &str,
        path_and_query: &str,
    ) -> String {
        self.sign_at(audience, actor, method, path_and_query, now_secs())
    }

    fn sign_at(
        &self,
        audience: &str,
        actor: &ActorIdentity,
        method: &str,
        path_and_query: &str,
        now: i64,
    ) -> String {
        let claims = ActorClaims {
            iss: self.issuer.clone(),
            aud: audience.to_string(),
            sub: actor.user_id,
            usr: actor.username.clone(),
            role: actor.role.clone(),
            iat: now,
            exp: now + self.ttl_secs,
            htm: method.to_ascii_uppercase(),
            htu: path_and_query.to_string(),
            jti: uuid::Uuid::new_v4().simple().to_string(),
            rid: actor.request_id.clone(),
            ip: actor.ip.clone(),
        };
        self.sign_claims(&claims)
    }

    fn sign_claims(&self, claims: &ActorClaims) -> String {
        // ActorClaims 只含字符串/整数/UUID，序列化不会失败。
        let json = serde_json::to_vec(claims).unwrap_or_default();
        let signed = format!("{V2_PREFIX}{}", URL_SAFE_NO_PAD.encode(json));
        let mut mac =
            HmacSha256::new_from_slice(self.key.as_ref()).expect("HMAC accepts any key length");
        mac.update(signed.as_bytes());
        let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        format!("{signed}.{signature}")
    }
}

/// 下游验签器（含进程内 jti 重放缓存，按副本独立）。
pub struct ActorVerifier {
    keys: Vec<Zeroizing<[u8; 32]>>,
    audience: String,
    seen: Mutex<HashMap<String, i64>>,
}

impl std::fmt::Debug for ActorVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActorVerifier")
            .field("audience", &self.audience)
            .field("v2_keys", &self.keys.len())
            .finish_non_exhaustive()
    }
}

impl ActorVerifier {
    /// `v2_masters` 是当前主令牌和可选的上一代，各自派生一把 HMAC 密钥。
    #[must_use]
    pub fn new(audience: &str, v2_masters: &[&str]) -> Self {
        let keys = v2_masters
            .iter()
            .map(|master| actor_hmac_key(master))
            .collect();
        Self {
            keys,
            audience: audience.to_string(),
            seen: Mutex::new(HashMap::new()),
        }
    }

    /// 校验签名、受众、时效、方法/路径绑定与重放。
    ///
    /// # Errors
    ///
    /// 任一校验失败返回对应 [`ActorError`]。
    pub fn verify(
        &self,
        token: &str,
        method: &str,
        path_and_query: &str,
    ) -> Result<ActorClaims, ActorError> {
        self.verify_at(token, method, path_and_query, now_secs())
    }

    fn verify_at(
        &self,
        token: &str,
        method: &str,
        path_and_query: &str,
        now: i64,
    ) -> Result<ActorClaims, ActorError> {
        if token.len() > MAX_TOKEN_LEN {
            return Err(ActorError::Malformed);
        }
        let (signed, signature_b64) = token.rsplit_once('.').ok_or(ActorError::Malformed)?;
        let payload_b64 = signed
            .strip_prefix(V2_PREFIX)
            .ok_or(ActorError::Malformed)?;
        let signature = URL_SAFE_NO_PAD
            .decode(signature_b64)
            .map_err(|_| ActorError::Malformed)?;
        self.verify_hmac(signed, &signature)?;
        self.finish_claims(payload_b64, method, path_and_query, now)
    }

    fn verify_hmac(&self, signed: &str, signature: &[u8]) -> Result<(), ActorError> {
        if signature.len() != HMAC_LEN {
            return Err(ActorError::Malformed);
        }
        if self.keys.is_empty() {
            return Err(ActorError::Malformed);
        }
        let mut ok = false;
        for secret in &self.keys {
            let mut mac =
                HmacSha256::new_from_slice(secret.as_ref()).expect("HMAC accepts any key length");
            mac.update(signed.as_bytes());
            // verify_slice 对单把密钥是常量时间；两代密钥都算完再取值，不提前返回。
            ok |= mac.verify_slice(signature).is_ok();
        }
        if ok {
            Ok(())
        } else {
            Err(ActorError::BadSignature)
        }
    }

    fn finish_claims(
        &self,
        payload_b64: &str,
        method: &str,
        path_and_query: &str,
        now: i64,
    ) -> Result<ActorClaims, ActorError> {
        let payload = URL_SAFE_NO_PAD
            .decode(payload_b64)
            .map_err(|_| ActorError::Malformed)?;
        let claims: ActorClaims =
            serde_json::from_slice(&payload).map_err(|_| ActorError::Malformed)?;
        if claims.aud != self.audience {
            return Err(ActorError::Audience);
        }
        if claims.exp <= claims.iat || claims.exp - claims.iat > MAX_TTL_SECS {
            return Err(ActorError::LifetimeTooLong);
        }
        if claims.iat > now + CLOCK_SKEW_SECS {
            return Err(ActorError::NotYetValid);
        }
        if now > claims.exp + CLOCK_SKEW_SECS {
            return Err(ActorError::Expired);
        }
        if !claims.htm.eq_ignore_ascii_case(method) {
            return Err(ActorError::Method);
        }
        if claims.htu != path_and_query {
            return Err(ActorError::Path);
        }
        self.remember_jti(&claims.jti, claims.exp + CLOCK_SKEW_SECS, now)?;
        Ok(claims)
    }

    fn remember_jti(&self, jti: &str, expires_at: i64, now: i64) -> Result<(), ActorError> {
        if jti.is_empty() || jti.len() > 64 {
            return Err(ActorError::Malformed);
        }
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.get(jti).is_some_and(|&exp| exp >= now) {
            return Err(ActorError::Replayed);
        }
        if seen.len() >= REPLAY_CACHE_LIMIT {
            seen.retain(|_, exp| *exp >= now);
            if seen.len() >= REPLAY_CACHE_LIMIT {
                // 有效期内的 jti 过多：宁可拒绝也不放过可能的重放。
                return Err(ActorError::Replayed);
            }
        }
        seen.insert(jti.to_string(), expires_at);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MASTER: &str = "example-master";

    fn signer() -> ActorSigner {
        ActorSigner::hmac_v2(MASTER, ISSUER_MGMT)
    }

    fn verifier() -> ActorVerifier {
        ActorVerifier::new(AUDIENCE_CERT, &[MASTER])
    }

    fn identity() -> ActorIdentity {
        ActorIdentity {
            user_id: Some(uuid::Uuid::from_u128(42)),
            username: Some("alice".to_string()),
            role: Some("R_ADMIN".to_string()),
            request_id: Some("req-1".to_string()),
            ip: Some("203.0.113.9".to_string()),
        }
    }

    #[test]
    fn roundtrip_binds_method_path_and_actor() {
        let s = signer();
        let v = verifier();
        let token = s.sign_at(AUDIENCE_CERT, &identity(), "post", "/issue?x=1", 1_000);
        assert!(token.starts_with(V2_PREFIX), "{token}");
        let claims = v
            .verify_at(&token, "POST", "/issue?x=1", 1_010)
            .expect("valid");
        assert_eq!(claims.sub, Some(uuid::Uuid::from_u128(42)));
        assert_eq!(claims.usr.as_deref(), Some("alice"));
        assert_eq!(claims.rid.as_deref(), Some("req-1"));
        assert_eq!(claims.exp - claims.iat, 30);
    }

    #[test]
    fn rejects_replay_method_path_audience() {
        let s = signer();
        let v = verifier();
        let token = s.sign_at(AUDIENCE_CERT, &identity(), "POST", "/issue", 1_000);
        assert_eq!(
            v.verify_at(&token, "PUT", "/issue", 1_001),
            Err(ActorError::Method)
        );
        assert_eq!(
            v.verify_at(&token, "POST", "/revoke/1", 1_001),
            Err(ActorError::Path)
        );
        v.verify_at(&token, "POST", "/issue", 1_001).expect("first");
        assert_eq!(
            v.verify_at(&token, "POST", "/issue", 1_002),
            Err(ActorError::Replayed)
        );
        let other = s.sign_at("mazbri-other", &identity(), "POST", "/issue", 1_000);
        assert_eq!(
            v.verify_at(&other, "POST", "/issue", 1_001),
            Err(ActorError::Audience)
        );
    }

    #[test]
    fn rejects_expired_future_and_long_lived() {
        let s = signer();
        let v = verifier();
        let token = s.sign_at(AUDIENCE_CERT, &identity(), "GET", "/x", 1_000);
        assert_eq!(
            v.verify_at(&token, "GET", "/x", 1_000 + 30 + CLOCK_SKEW_SECS + 1),
            Err(ActorError::Expired)
        );
        assert_eq!(
            v.verify_at(&token, "GET", "/x", 1_000 - CLOCK_SKEW_SECS - 1),
            Err(ActorError::NotYetValid)
        );
        let mut claims: ActorClaims = {
            let payload = token.split('.').nth(1).expect("payload");
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).expect("b64")).expect("json")
        };
        claims.exp = claims.iat + MAX_TTL_SECS + 1;
        let long = s.sign_claims(&claims);
        assert_eq!(
            v.verify_at(&long, "GET", "/x", 1_001),
            Err(ActorError::LifetimeTooLong)
        );
        assert_eq!(s.with_ttl_secs(3_600).ttl_secs, MAX_TTL_SECS);
    }

    #[test]
    fn rejects_tampering_foreign_keys_and_legacy_v1() {
        let s = signer();
        let v = verifier();
        let token = s.sign_at(AUDIENCE_CERT, &identity(), "GET", "/x", 1_000);
        let (head, sig) = token.rsplit_once('.').expect("token");
        let mut claims: ActorClaims = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(head.strip_prefix(V2_PREFIX).expect("prefix"))
                .expect("b64"),
        )
        .expect("json");
        claims.role = Some("R_SUPER".to_string());
        let forged = format!(
            "{V2_PREFIX}{}.{sig}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).expect("json"))
        );
        assert_eq!(
            v.verify_at(&forged, "GET", "/x", 1_001),
            Err(ActorError::BadSignature)
        );
        let foreign = ActorSigner::hmac_v2("other-master", ISSUER_MGMT);
        let token = foreign.sign_at(AUDIENCE_CERT, &identity(), "GET", "/x", 1_000);
        assert_eq!(
            v.verify_at(&token, "GET", "/x", 1_001),
            Err(ActorError::BadSignature)
        );
        for garbage in [
            "",
            "v1.",
            "v1.e30.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "v2.x.y",
            "v2.!!.??",
            "v3.x.y",
        ] {
            assert_eq!(
                v.verify_at(garbage, "GET", "/x", 1_001),
                Err(ActorError::Malformed),
                "{garbage}"
            );
        }
    }

    #[test]
    fn replay_cache_purges_expired_entries() {
        let v = verifier();
        v.remember_jti("a", 10, 0).expect("insert");
        assert_eq!(v.remember_jti("a", 10, 5), Err(ActorError::Replayed));
        v.remember_jti("a", 30, 11).expect("expired entry reusable");
    }

    #[test]
    fn hkdf_example_vector_and_dual_generation_rotation() {
        let key = actor_hmac_key(MASTER);
        assert_eq!(
            hex::encode(key.as_slice()),
            "737b8a206fce5b1ac2681c7a08e1d407c88fa24cdead36a17ab4186eeba2f741"
        );
        let v = ActorVerifier::new(AUDIENCE_CERT, &["new-master", "old-master"]);
        let new_tok = ActorSigner::hmac_v2("new-master", ISSUER_MGMT).sign_at(
            AUDIENCE_CERT,
            &identity(),
            "POST",
            "/revoke/1",
            1_000,
        );
        let old_tok = ActorSigner::hmac_v2("old-master", ISSUER_MGMT).sign_at(
            AUDIENCE_CERT,
            &identity(),
            "POST",
            "/revoke/2",
            1_000,
        );
        assert!(v.verify_at(&new_tok, "POST", "/revoke/1", 1_001).is_ok());
        assert!(v.verify_at(&old_tok, "POST", "/revoke/2", 1_001).is_ok());
    }
}
