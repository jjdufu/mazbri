//! Sign JWT at `apply_auth` time (not a token-endpoint exchange).
use mazbri_core::num::SaturatingFrom;

use chrono::{DateTime, Utc};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

use mazbri_core::AuthJwtSpec;

use crate::auth::credential;
use crate::token_cache::{CachedToken, TokenCache};
use crate::types::ExecuteError;

pub fn jwt_algorithm(spec: Option<&AuthJwtSpec>) -> Result<Algorithm, ExecuteError> {
    let raw = spec
        .map(|s| s.algorithm.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("HS256");
    match raw {
        "HS256" => Ok(Algorithm::HS256),
        "HS384" => Ok(Algorithm::HS384),
        "HS512" => Ok(Algorithm::HS512),
        "RS256" => Ok(Algorithm::RS256),
        "RS384" => Ok(Algorithm::RS384),
        "RS512" => Ok(Algorithm::RS512),
        other => Err(ExecuteError::SpecInvalid(format!(
            "jwt algorithm '{other}' unsupported"
        ))),
    }
}

/// 签名参数：算法、有效期（秒）、kid、claims 模板。
struct JwtParams {
    algo: Algorithm,
    ttl: u64,
    kid: Option<String>,
    claims_tpl: String,
}

fn jwt_params(spec: Option<&AuthJwtSpec>) -> Result<JwtParams, ExecuteError> {
    let algo = jwt_algorithm(spec)?;
    let ttl = spec
        .and_then(|s| s.ttl_secs)
        .filter(|n| *n > 0)
        .unwrap_or(300);
    let kid = spec
        .and_then(|s| s.kid.as_deref().map(str::trim).filter(|s| !s.is_empty()))
        .map(str::to_string);
    let claims_tpl = spec
        .and_then(|s| s.claims_tpl.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("{\"sub\":\"mazbri\"}")
        .to_string();
    Ok(JwtParams {
        algo,
        ttl,
        kid,
        claims_tpl,
    })
}

/// JWT 在令牌缓存中的键（渠道缓存键 + 算法/有效期/claims 模板）。
///
/// # Errors
///
/// 算法不受支持时返回 [`ExecuteError::SpecInvalid`]。
pub fn jwt_cache_key(cache_key: &str, spec: Option<&AuthJwtSpec>) -> Result<String, ExecuteError> {
    let p = jwt_params(spec)?;
    Ok(format!(
        "{cache_key}:jwt:{:?}:{}:{}",
        p.algo, p.ttl, p.claims_tpl
    ))
}

/// 以 `jwt_key`（见 [`jwt_cache_key`]）缓存签出的 JWT。
#[cfg(test)]
pub async fn sign_jwt(
    token_cache: &Arc<TokenCache>,
    jwt_key: &str,
    spec: Option<&AuthJwtSpec>,
    credentials: &HashMap<String, String>,
    now: DateTime<Utc>,
) -> Result<String, ExecuteError> {
    sign_jwt_with_lead(
        token_cache,
        jwt_key,
        spec,
        credentials,
        now,
        std::time::Duration::ZERO,
    )
    .await
}

/// 支持提前续签窗口的 JWT 签发与缓存（用于 `ws_unary` 预热保活）。
pub async fn sign_jwt_with_lead(
    token_cache: &Arc<TokenCache>,
    jwt_key: &str,
    spec: Option<&AuthJwtSpec>,
    credentials: &HashMap<String, String>,
    now: DateTime<Utc>,
    preempt_lead: std::time::Duration,
) -> Result<String, ExecuteError> {
    let JwtParams {
        algo,
        ttl,
        kid,
        claims_tpl,
    } = jwt_params(spec)?;
    let raw_key = raw_signing_credential(algo, credentials)?;
    let now_c = now;
    token_cache
        .get_token_timed_with_lead(jwt_key, preempt_lead, || {
            let raw_key = raw_key.to_string();
            async move {
                let encoding_key = parse_encoding_key(algo, &raw_key).map_err(|e| e.to_string())?;
                let token =
                    encode_jwt(algo, &encoding_key, kid.as_deref(), &claims_tpl, ttl, now_c)
                        .map_err(|e| e.to_string())?;
                Ok(CachedToken {
                    token,
                    expires_at: now_c + chrono::Duration::seconds(i64::saturating_from(ttl)),
                })
            }
        })
        .await
        .map(|(token, _)| token)
        .map_err(ExecuteError::AuthTokenFailed)
}

pub fn encode_jwt(
    algo: Algorithm,
    encoding_key: &EncodingKey,
    kid: Option<&str>,
    claims_tpl: &str,
    ttl_secs: u64,
    now: DateTime<Utc>,
) -> Result<String, ExecuteError> {
    let mut claims: Value =
        serde_json::from_str(claims_tpl).unwrap_or_else(|_| serde_json::json!({"sub": "mazbri"}));
    let obj = claims
        .as_object_mut()
        .ok_or_else(|| ExecuteError::SpecInvalid("jwt claims_tpl must be a JSON object".into()))?;
    let exp = now.timestamp() + i64::saturating_from(ttl_secs);
    obj.insert("iat".into(), Value::from(now.timestamp()));
    obj.insert("exp".into(), Value::from(exp));
    let mut header = Header::new(algo);
    if let Some(k) = kid.filter(|s| !s.is_empty()) {
        header.kid = Some(k.to_string());
    }
    encode(&header, obj, encoding_key)
        .map_err(|e| ExecuteError::AuthTokenFailed(format!("jwt encode: {e}")))
}

fn raw_signing_credential(
    algo: Algorithm,
    credentials: &HashMap<String, String>,
) -> Result<&str, ExecuteError> {
    match algo {
        Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512 => {
            credential(credentials, &["jwt_secret", "secret"]).ok_or_else(|| {
                ExecuteError::AuthTokenFailed("jwt HS* missing jwt_secret/secret".into())
            })
        }
        Algorithm::RS256 | Algorithm::RS384 | Algorithm::RS512 => {
            credential(credentials, &["jwt_private_key", "private_key"]).ok_or_else(|| {
                ExecuteError::AuthTokenFailed("jwt RS* missing jwt_private_key/private_key".into())
            })
        }
        _ => Err(ExecuteError::SpecInvalid(
            "jwt algorithm unsupported".into(),
        )),
    }
}

fn parse_encoding_key(algo: Algorithm, raw: &str) -> Result<EncodingKey, ExecuteError> {
    match algo {
        Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512 => {
            EncodingKey::from_secret(raw.as_bytes())
                .map_err(|e| ExecuteError::AuthTokenFailed(format!("jwt secret: {e}")))
        }
        Algorithm::RS256 | Algorithm::RS384 | Algorithm::RS512 => {
            EncodingKey::from_rsa_pem(raw.as_bytes())
                .map_err(|e| ExecuteError::AuthTokenFailed(format!("jwt rsa pem: {e}")))
        }
        _ => Err(ExecuteError::SpecInvalid(
            "jwt algorithm unsupported".into(),
        )),
    }
}

#[cfg(test)]
fn encoding_key(
    algo: Algorithm,
    credentials: &HashMap<String, String>,
) -> Result<EncodingKey, ExecuteError> {
    let raw = raw_signing_credential(algo, credentials)?;
    parse_encoding_key(algo, raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use jsonwebtoken::{DecodingKey, Validation, decode};

    #[test]
    fn hs256_roundtrip() {
        let now = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let key = EncodingKey::from_secret(b"s3cret").unwrap();
        let token = encode_jwt(
            Algorithm::HS256,
            &key,
            None,
            r#"{"sub":"mazbri"}"#,
            300,
            now,
        )
        .unwrap();
        let mut validation = Validation::new(Algorithm::HS256);
        validation.validate_exp = false;
        let data = decode::<Value>(
            &token,
            &DecodingKey::from_secret(b"s3cret").unwrap(),
            &validation,
        )
        .unwrap();
        assert_eq!(data.claims["sub"], "mazbri");
        assert_eq!(data.claims["exp"], now.timestamp() + 300);
    }

    #[test]
    fn empty_hmac_secret_is_rejected() {
        assert!(EncodingKey::from_secret(b"").is_err());
        assert!(DecodingKey::from_secret(b"").is_err());
        let creds = HashMap::from([("jwt_secret".to_string(), String::new())]);
        assert!(encoding_key(Algorithm::HS256, &creds).is_err());
    }

    #[tokio::test]
    async fn sign_jwt_skips_pem_parse_on_cache_hit_and_rejects_removed_credentials() {
        use std::time::Duration;

        let cache = Arc::new(TokenCache::new(Duration::from_secs(30)));
        let rs_spec = AuthJwtSpec {
            algorithm: "RS256".into(),
            ttl_secs: Some(600),
            kid: None,
            claims_tpl: None,
        };
        let key = jwt_cache_key("sup:ch", Some(&rs_spec)).unwrap();
        let now = Utc::now();

        // Pre-seed cache with a fresh token to verify cache hit does not parse PEM.
        cache
            .get_token(&key, || async move {
                Ok(CachedToken {
                    token: "cached-rs256-jwt".into(),
                    expires_at: now + chrono::Duration::seconds(600),
                })
            })
            .await
            .unwrap();

        // Non-empty placeholder PEM would fail EncodingKey::from_rsa_pem if parsed eagerly.
        let non_empty_invalid_pem =
            HashMap::from([("jwt_private_key".to_string(), "not-a-valid-pem".to_string())]);
        let hit = sign_jwt(&cache, &key, Some(&rs_spec), &non_empty_invalid_pem, now)
            .await
            .expect("cache hit must skip PEM parsing");
        assert_eq!(hit, "cached-rs256-jwt");

        // Removing credentials must still fail immediately even if the token is cached.
        let empty_creds = HashMap::new();
        assert!(
            sign_jwt(&cache, &key, Some(&rs_spec), &empty_creds, now)
                .await
                .is_err()
        );
    }
}
