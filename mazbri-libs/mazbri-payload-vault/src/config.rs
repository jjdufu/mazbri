use crate::VaultError;
use serde::{Deserialize, Serialize};
use std::fmt;
use url::Url;

const fn default_connect_timeout_secs() -> u64 {
    5
}

const fn default_request_timeout_secs() -> u64 {
    30
}

/// Configuration for S3-compatible payload vault storage (`RustFS`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaultConfig {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub access_key: String,
    pub secret_key: String,
    #[serde(default = "default_connect_timeout_secs")]
    pub connect_timeout_secs: u64,
    #[serde(default = "default_request_timeout_secs")]
    pub request_timeout_secs: u64,
}

impl fmt::Debug for VaultConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultConfig")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("access_key", &self.access_key)
            .field("secret_key", &"***")
            .field("connect_timeout_secs", &self.connect_timeout_secs)
            .field("request_timeout_secs", &self.request_timeout_secs)
            .finish()
    }
}

impl VaultConfig {
    /// Validates vault endpoint, credentials, bucket name, and timeout bounds.
    ///
    /// # Errors
    ///
    /// Returns [`VaultError::InvalidConfig`] if any field violates syntax or range constraints.
    pub fn validate(&self) -> Result<(), VaultError> {
        let parsed = self.parse_endpoint()?;
        if parsed.host_str().is_none() {
            return Err(VaultError::InvalidConfig(
                "payload_vault.endpoint must contain a host".to_string(),
            ));
        }
        if self.region.trim().is_empty() {
            return Err(VaultError::InvalidConfig(
                "payload_vault.region must not be empty".to_string(),
            ));
        }
        validate_bucket_name(&self.bucket)?;
        if self.access_key.trim().is_empty() {
            return Err(VaultError::InvalidConfig(
                "payload_vault.access_key must not be empty".to_string(),
            ));
        }
        if self.secret_key.is_empty() {
            return Err(VaultError::InvalidConfig(
                "payload_vault.secret_key must not be empty".to_string(),
            ));
        }
        if self.connect_timeout_secs == 0 {
            return Err(VaultError::InvalidConfig(
                "payload_vault.connect_timeout_secs must be >= 1".to_string(),
            ));
        }
        if self.request_timeout_secs == 0 {
            return Err(VaultError::InvalidConfig(
                "payload_vault.request_timeout_secs must be >= 1".to_string(),
            ));
        }
        Ok(())
    }

    pub(crate) fn normalized_endpoint_and_host(&self) -> Result<(String, String), VaultError> {
        let parsed = self.parse_endpoint()?;
        let host = parsed.host_str().ok_or_else(|| {
            VaultError::InvalidConfig("payload_vault.endpoint missing host".to_string())
        })?;
        let host_header = match parsed.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        };
        let scheme = parsed.scheme();
        let base_url = format!("{scheme}://{host_header}");
        Ok((base_url, host_header))
    }

    fn parse_endpoint(&self) -> Result<Url, VaultError> {
        let raw = self.endpoint.trim();
        let parsed = Url::parse(raw)
            .map_err(|e| VaultError::InvalidConfig(format!("invalid endpoint URL: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(VaultError::InvalidConfig(
                "payload_vault.endpoint scheme must be http or https".to_string(),
            ));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(VaultError::InvalidConfig(
                "payload_vault.endpoint must not include userinfo".to_string(),
            ));
        }
        if parsed.host_str().is_none() {
            return Err(VaultError::InvalidConfig(
                "payload_vault.endpoint missing host".to_string(),
            ));
        }
        if !matches!(parsed.path(), "" | "/") {
            return Err(VaultError::InvalidConfig(
                "payload_vault.endpoint path must be empty or '/'".to_string(),
            ));
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(VaultError::InvalidConfig(
                "payload_vault.endpoint must not contain query or fragment".to_string(),
            ));
        }
        Ok(parsed)
    }
}

impl mazbri_core::ValidateConfig for VaultConfig {
    fn validate(&self) -> anyhow::Result<()> {
        Self::validate(self).map_err(|e| anyhow::anyhow!("{e}"))
    }
}

fn validate_bucket_name(bucket: &str) -> Result<(), VaultError> {
    let bytes = bucket.as_bytes();
    let valid_len = (3..=63).contains(&bytes.len());
    let valid_chars = bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-');
    let valid_edges = bytes
        .first()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && bytes
            .last()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if !(valid_len && valid_chars && valid_edges) {
        return Err(VaultError::InvalidConfig(format!(
            "invalid payload_vault.bucket '{bucket}'"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> VaultConfig {
        VaultConfig {
            endpoint: "http://rustfs.mazbri.local:19000/".to_string(),
            region: "us-east-1".to_string(),
            bucket: "mazbri-vault".to_string(),
            access_key: "mazbri_vault_rw".to_string(),
            secret_key: "super-secret-rustfs-key".to_string(),
            connect_timeout_secs: 5,
            request_timeout_secs: 30,
        }
    }

    #[test]
    fn debug_masks_secret_key_and_validate_accepts_valid_config() {
        let cfg = sample_config();
        assert!(cfg.validate().is_ok());
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret-rustfs-key"));
        assert!(dbg.contains("***"));
        let (base, host) = cfg.normalized_endpoint_and_host().expect("endpoint");
        assert_eq!(base, "http://rustfs.mazbri.local:19000");
        assert_eq!(host, "rustfs.mazbri.local:19000");
    }

    #[test]
    fn validate_rejects_bad_endpoint_paths_queries_and_unknown_fields() {
        let mut bad_path = sample_config();
        bad_path.endpoint = "https://s3.example.com/prefix".to_string();
        assert!(bad_path.validate().is_err());

        let mut bad_query = sample_config();
        bad_query.endpoint = "https://s3.example.com/?a=1".to_string();
        assert!(bad_query.validate().is_err());

        let mut bad_frag = sample_config();
        bad_frag.endpoint = "https://s3.example.com/#frag".to_string();
        assert!(bad_frag.validate().is_err());

        let mut bad_scheme = sample_config();
        bad_scheme.endpoint = "ftp://s3.example.com".to_string();
        assert!(bad_scheme.validate().is_err());

        let toml_unknown = r#"
            endpoint = "http://rustfs.mazbri.local:19000"
            region = "us-east-1"
            bucket = "mazbri-vault"
            access_key = "ak"
            secret_key = "sk"
            extra_field = 1
        "#;
        assert!(toml::from_str::<VaultConfig>(toml_unknown).is_err());
    }
}
