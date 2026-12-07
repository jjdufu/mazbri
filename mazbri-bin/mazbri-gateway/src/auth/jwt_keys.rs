use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use jsonwebtoken::{DecodingKey, EncodingKey};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone)]
pub struct JwtKeyEntry {
    pub secret: String,
    pub not_before: Option<DateTime<Utc>>,
    pub not_after: Option<DateTime<Utc>>,
}

impl JwtKeyEntry {
    fn is_valid_at(&self, now: DateTime<Utc>) -> bool {
        self.not_before.is_none_or(|ts| now >= ts) && self.not_after.is_none_or(|ts| now < ts)
    }
}

pub type SharedJwtKeyring = Arc<ArcSwap<JwtHs256Keyring>>;

#[derive(Clone)]
pub struct JwtHs256Keyring {
    current_kid: String,
    keys: Arc<HashMap<String, JwtKeyEntry>>,
}

impl JwtHs256Keyring {
    pub fn new(current_kid: impl Into<String>, current_secret: impl Into<String>) -> Self {
        let current_kid = current_kid.into();
        let current_secret = current_secret.into();
        let mut keys = HashMap::new();
        keys.insert(
            current_kid.clone(),
            JwtKeyEntry {
                secret: current_secret,
                not_before: None,
                not_after: None,
            },
        );
        Self {
            current_kid,
            keys: Arc::new(keys),
        }
    }

    #[must_use]
    pub fn with_timed_keys(mut self, extra: Vec<(String, JwtKeyEntry)>) -> Self {
        let keys = Arc::make_mut(&mut self.keys);
        for (kid, entry) in extra {
            keys.entry(kid).or_insert(entry);
        }
        self
    }

    #[must_use]
    pub fn current_kid(&self) -> &str {
        &self.current_kid
    }

    /// # Errors
    ///
    /// 当前密钥为空（无法用于 HMAC 签名）时返回错误。
    pub fn encoding_key(&self) -> Result<EncodingKey, jsonwebtoken::errors::Error> {
        EncodingKey::from_secret(self.current_secret().as_bytes())
    }

    #[must_use]
    pub fn decoding_key(&self, kid: &str) -> Option<DecodingKey> {
        self.decoding_key_at(kid, Utc::now())
    }

    #[must_use]
    pub fn decoding_key_at(&self, kid: &str, now: DateTime<Utc>) -> Option<DecodingKey> {
        let entry = self.keys.get(kid)?;
        if !entry.is_valid_at(now) {
            return None;
        }
        DecodingKey::from_secret(entry.secret.as_bytes()).ok()
    }

    fn current_secret(&self) -> &str {
        self.keys
            .get(&self.current_kid)
            .map_or_default(|entry| entry.secret.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::{JwtHs256Keyring, JwtKeyEntry};
    use chrono::{Duration, Utc};

    #[test]
    fn empty_secret_rejected_and_valid_secret_accepted() {
        let empty = JwtHs256Keyring::new("k0", "");
        assert!(empty.encoding_key().is_err());
        assert!(empty.decoding_key("k0").is_none());

        let valid = JwtHs256Keyring::new("k1", "non-empty-secret").with_timed_keys(vec![(
            "k-empty".to_string(),
            JwtKeyEntry {
                secret: String::new(),
                not_before: None,
                not_after: None,
            },
        )]);
        assert!(valid.encoding_key().is_ok());
        assert!(valid.decoding_key("k1").is_some());
        assert!(valid.decoding_key("k-empty").is_none());
    }

    #[test]
    fn enforces_not_before_and_not_after_at_verification_time() {
        let now = Utc::now();
        let ring = JwtHs256Keyring::new("primary", "primary-secret").with_timed_keys(vec![
            (
                "expired".to_string(),
                JwtKeyEntry {
                    secret: "old-secret".to_string(),
                    not_before: Some(now - Duration::hours(2)),
                    not_after: Some(now - Duration::seconds(1)),
                },
            ),
            (
                "future".to_string(),
                JwtKeyEntry {
                    secret: "future-secret".to_string(),
                    not_before: Some(now + Duration::hours(1)),
                    not_after: Some(now + Duration::hours(2)),
                },
            ),
            (
                "active".to_string(),
                JwtKeyEntry {
                    secret: "active-secret".to_string(),
                    not_before: Some(now - Duration::minutes(5)),
                    not_after: Some(now + Duration::minutes(5)),
                },
            ),
        ]);
        assert!(ring.decoding_key_at("expired", now).is_none());
        assert!(ring.decoding_key_at("future", now).is_none());
        assert!(ring.decoding_key_at("active", now).is_some());
        assert!(
            ring.decoding_key_at("active", now + Duration::minutes(6))
                .is_none()
        );
        // Unknown kid folds cleanly to None without revealing active kids.
        assert!(ring.decoding_key_at("unknown-kid-xyz", now).is_none());
        assert!(ring.decoding_key_at("", now).is_none());
    }
}
