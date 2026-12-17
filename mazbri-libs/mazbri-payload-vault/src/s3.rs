use crate::VaultError;
use crate::config::VaultConfig;
use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use chrono::{DateTime, Utc};
use hmac::digest::KeyInit;
use hmac::{Hmac, Mac};
use reqwest::header::{
    AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderMap, HeaderName, HeaderValue,
};
use reqwest::{Method, StatusCode};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::RwLock;
use std::time::Duration;

const AMZ_DATE_HEADER: &str = "x-amz-date";
const AMZ_CONTENT_SHA256_HEADER: &str = "x-amz-content-sha256";

type HmacSha256 = Hmac<Sha256>;

/// Transport-agnostic object store interface for payload vault operations.
#[async_trait]
pub trait PayloadVaultStore: Send + Sync {
    /// Stores `body` at `key` with the given `content_type`.
    ///
    /// # Errors
    ///
    /// Returns [`VaultError`] if key validation or storage write fails.
    async fn put_object(
        &self,
        key: &str,
        content_type: &str,
        body: Bytes,
    ) -> Result<(), VaultError>;

    /// Streams object `key` up to `max_bytes`; returns `Ok(None)` when missing (HTTP 404).
    ///
    /// # Errors
    ///
    /// Returns [`VaultError::ObjectTooLarge`] if size exceeds `max_bytes`, or another [`VaultError`]
    /// on storage/network errors.
    async fn get_object(&self, key: &str, max_bytes: usize) -> Result<Option<Bytes>, VaultError>;

    /// Checks existence and byte size of `key`; returns `Ok(None)` when missing (HTTP 404).
    ///
    /// # Errors
    ///
    /// Returns [`VaultError`] on key validation or storage/network failure.
    async fn head_object(&self, key: &str) -> Result<Option<u64>, VaultError>;
}

/// Zero-SDK AWS `SigV4` path-style S3 client for `RustFS`.
#[derive(Clone)]
pub struct S3VaultStore {
    config: VaultConfig,
    base_url: String,
    host_header: String,
    client: reqwest::Client,
}

impl S3VaultStore {
    /// Builds a new [`S3VaultStore`] from validated [`VaultConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`VaultError::InvalidConfig`] if configuration is invalid or client build fails.
    pub fn new(config: VaultConfig) -> Result<Self, VaultError> {
        config.validate()?;
        let (base_url, host_header) = config.normalized_endpoint_and_host()?;
        let client = mazbri_core::net::build_internal_http_client(
            Duration::from_secs(config.request_timeout_secs),
            Duration::from_secs(config.connect_timeout_secs),
        )
        .map_err(|e| VaultError::InvalidConfig(format!("build S3 HTTP client failed: {e}")))?;
        Ok(Self {
            config,
            base_url,
            host_header,
            client,
        })
    }

    fn build_object_request(
        &self,
        method: &Method,
        key: &str,
        content_type: Option<&str>,
        body: &[u8],
    ) -> Result<(String, HeaderMap), VaultError> {
        validate_object_key(key)?;
        let raw_path = format!("/{}/{key}", self.config.bucket);
        let canonical_uri = aws_uri_encode(&raw_path, false);
        let url = format!("{}{canonical_uri}", self.base_url);

        let signed = sign_sigv4(&SigV4Request {
            method: method.as_str(),
            canonical_uri: &canonical_uri,
            canonical_query: "",
            host: &self.host_header,
            body,
            region: &self.config.region,
            service: "s3",
            access_key: &self.config.access_key,
            secret_key: &self.config.secret_key,
            now: Utc::now(),
        });

        let mut headers = HeaderMap::new();
        headers.insert(
            HOST,
            HeaderValue::from_str(&self.host_header)
                .map_err(|e| VaultError::InvalidConfig(format!("invalid Host header: {e}")))?,
        );
        headers.insert(
            HeaderName::from_static(AMZ_DATE_HEADER),
            HeaderValue::from_str(&signed.amz_date)
                .map_err(|e| VaultError::Storage(format!("invalid x-amz-date: {e}")))?,
        );
        headers.insert(
            HeaderName::from_static(AMZ_CONTENT_SHA256_HEADER),
            HeaderValue::from_str(&signed.payload_sha256)
                .map_err(|e| VaultError::Storage(format!("invalid x-amz-content-sha256: {e}")))?,
        );
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&signed.authorization)
                .map_err(|e| VaultError::Storage(format!("invalid Authorization: {e}")))?,
        );
        if let Some(ct) = content_type {
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_str(ct)
                    .map_err(|e| VaultError::InvalidConfig(format!("invalid Content-Type: {e}")))?,
            );
        }
        Ok((url, headers))
    }
}

#[async_trait]
impl PayloadVaultStore for S3VaultStore {
    async fn put_object(
        &self,
        key: &str,
        content_type: &str,
        body: Bytes,
    ) -> Result<(), VaultError> {
        let (url, headers) =
            self.build_object_request(&Method::PUT, key, Some(content_type), &body)?;
        let resp = self
            .client
            .put(&url)
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(|e| VaultError::TransientStorage(format!("S3 PUT failed: {e}")))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        Err(classify_http_error("PUT", key, status))
    }

    async fn get_object(&self, key: &str, max_bytes: usize) -> Result<Option<Bytes>, VaultError> {
        let (url, headers) = self.build_object_request(&Method::GET, key, None, &[])?;
        let mut resp = self
            .client
            .get(&url)
            .headers(headers)
            .send()
            .await
            .map_err(|e| VaultError::TransientStorage(format!("S3 GET failed: {e}")))?;
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(classify_http_error("GET", key, status));
        }

        if let Some(content_len) = resp.content_length() {
            let exceeds = !usize::try_from(content_len).is_ok_and(|len| len <= max_bytes);
            if exceeds {
                return Err(VaultError::ObjectTooLarge { max_bytes });
            }
        }

        let initial_cap = resp
            .content_length()
            .and_then(|len| usize::try_from(len).ok())
            .map_or(0, |len| len.min(max_bytes).min(64 * 1024));
        let mut buf = BytesMut::with_capacity(initial_cap);
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| VaultError::TransientStorage(format!("S3 GET stream failed: {e}")))?
        {
            let next_len = buf
                .len()
                .checked_add(chunk.len())
                .ok_or(VaultError::ObjectTooLarge { max_bytes })?;
            if next_len > max_bytes {
                return Err(VaultError::ObjectTooLarge { max_bytes });
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(Some(buf.freeze()))
    }

    async fn head_object(&self, key: &str) -> Result<Option<u64>, VaultError> {
        let (url, headers) = self.build_object_request(&Method::HEAD, key, None, &[])?;
        let resp = self
            .client
            .head(&url)
            .headers(headers)
            .send()
            .await
            .map_err(|e| VaultError::TransientStorage(format!("S3 HEAD failed: {e}")))?;
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(classify_http_error("HEAD", key, status));
        }
        let content_len = resp
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .unwrap_or(0);
        Ok(Some(content_len))
    }
}

fn classify_http_error(op: &str, key: &str, status: StatusCode) -> VaultError {
    let msg = format!("S3 {op} '{key}' returned HTTP {}", status.as_u16());
    if status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
    {
        VaultError::TransientStorage(msg)
    } else {
        VaultError::Storage(msg)
    }
}

fn validate_object_key(key: &str) -> Result<(), VaultError> {
    if key.is_empty()
        || key.starts_with('/')
        || key.contains('?')
        || key.contains('#')
        || key.split('/').any(|seg| seg == "..")
    {
        return Err(VaultError::InvalidConfig(format!(
            "invalid vault object key '{key}'"
        )));
    }
    Ok(())
}

/// Thread-safe in-memory [`PayloadVaultStore`] for deterministic unit and integration testing.
#[derive(Debug, Default)]
pub struct InMemoryVaultStore {
    objects: RwLock<HashMap<String, (String, Bytes)>>,
}

impl InMemoryVaultStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.objects
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[async_trait]
impl PayloadVaultStore for InMemoryVaultStore {
    async fn put_object(
        &self,
        key: &str,
        content_type: &str,
        body: Bytes,
    ) -> Result<(), VaultError> {
        validate_object_key(key)?;
        self.objects
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.to_string(), (content_type.to_string(), body));
        Ok(())
    }

    async fn get_object(&self, key: &str, max_bytes: usize) -> Result<Option<Bytes>, VaultError> {
        validate_object_key(key)?;
        let guard = self
            .objects
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some((_, body)) = guard.get(key) else {
            return Ok(None);
        };
        if body.len() > max_bytes {
            return Err(VaultError::ObjectTooLarge { max_bytes });
        }
        Ok(Some(body.clone()))
    }

    async fn head_object(&self, key: &str) -> Result<Option<u64>, VaultError> {
        validate_object_key(key)?;
        let guard = self
            .objects
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard
            .get(key)
            .map(|(_, body)| u64::try_from(body.len()).unwrap_or(u64::MAX)))
    }
}

pub(crate) struct SigV4Request<'a> {
    pub method: &'a str,
    pub canonical_uri: &'a str,
    pub canonical_query: &'a str,
    pub host: &'a str,
    pub body: &'a [u8],
    pub region: &'a str,
    pub service: &'a str,
    pub access_key: &'a str,
    pub secret_key: &'a str,
    pub now: DateTime<Utc>,
}

pub(crate) struct SigV4Signed {
    pub amz_date: String,
    pub payload_sha256: String,
    #[cfg(test)]
    pub canonical_request: String,
    #[cfg(test)]
    pub string_to_sign: String,
    #[cfg(test)]
    pub signature: String,
    pub authorization: String,
}

pub(crate) fn sign_sigv4(req: &SigV4Request<'_>) -> SigV4Signed {
    let amz_date = req.now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = req.now.format("%Y%m%d").to_string();
    let payload_sha256 = hex::encode(Sha256::digest(req.body));

    let mut header_pairs: [(&str, &str); 3] = [
        ("host", req.host),
        (AMZ_CONTENT_SHA256_HEADER, &payload_sha256),
        (AMZ_DATE_HEADER, &amz_date),
    ];
    header_pairs.sort_unstable_by(|a, b| a.0.cmp(b.0));

    let mut canonical_headers = String::new();
    let mut signed_names = Vec::with_capacity(header_pairs.len());
    for (k, v) in header_pairs {
        canonical_headers.push_str(k);
        canonical_headers.push(':');
        canonical_headers.push_str(v.trim());
        canonical_headers.push('\n');
        signed_names.push(k);
    }
    let signed_headers = signed_names.join(";");

    let canonical_request = format!(
        "{}\n{}\n{}\n{canonical_headers}\n{signed_headers}\n{payload_sha256}",
        req.method, req.canonical_uri, req.canonical_query
    );
    let canonical_request_hash = hex::encode(Sha256::digest(canonical_request.as_bytes()));

    let credential_scope = format!("{date_stamp}/{}/{}/aws4_request", req.region, req.service);
    let string_to_sign =
        format!("AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{canonical_request_hash}");

    let k_date = hmac_sha256(
        format!("AWS4{}", req.secret_key).as_bytes(),
        date_stamp.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, req.region.as_bytes());
    let k_service = hmac_sha256(&k_region, req.service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
        req.access_key
    );

    SigV4Signed {
        amz_date,
        payload_sha256,
        #[cfg(test)]
        canonical_request,
        #[cfg(test)]
        string_to_sign,
        #[cfg(test)]
        signature,
        authorization,
    }
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts keys of any length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

pub(crate) fn aws_uri_encode(input: &str, encode_slash: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'~')
            || (!encode_slash && b == b'/');
        if unreserved {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 0x0f)]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn sigv4_official_key_derivation_and_canonical_request_vector() {
        // Matches AWS SigV4 Test Suite (2015-08-30, us-east-1, AKIDEXAMPLE / wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY).
        let ts = Utc
            .with_ymd_and_hms(2015, 8, 30, 12, 36, 0)
            .single()
            .expect("utc");
        let signed = sign_sigv4(&SigV4Request {
            method: "GET",
            canonical_uri: "/examplebucket/test.txt",
            canonical_query: "",
            host: "example.amazonaws.com",
            body: b"",
            region: "us-east-1",
            service: "s3",
            access_key: "AKIDEXAMPLE",
            secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            now: ts,
        });

        assert_eq!(signed.amz_date, "20150830T123600Z");
        assert_eq!(
            signed.payload_sha256,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            signed.canonical_request,
            concat!(
                "GET\n",
                "/examplebucket/test.txt\n",
                "\n",
                "host:example.amazonaws.com\n",
                "x-amz-content-sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\n",
                "x-amz-date:20150830T123600Z\n",
                "\n",
                "host;x-amz-content-sha256;x-amz-date\n",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
            )
        );
        assert!(signed.string_to_sign.starts_with(
            "AWS4-HMAC-SHA256\n20150830T123600Z\n20150830/us-east-1/s3/aws4_request\n"
        ));
        assert_eq!(
            signed.signature,
            "64e7bfb90287385314e116f8c211010f42811ef81dc1c25ab682c3fa7d07b09e"
        );
        assert_eq!(
            signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=64e7bfb90287385314e116f8c211010f42811ef81dc1c25ab682c3fa7d07b09e"
        );
        assert_eq!(
            aws_uri_encode("/mazbri-vault/v1/a b+c/1.mzpv", false),
            "/mazbri-vault/v1/a%20b%2Bc/1.mzpv"
        );
    }

    #[tokio::test]
    async fn in_memory_vault_store_roundtrip_and_limits() {
        let store = InMemoryVaultStore::new();
        let key = "v1/snapshots/t1/8001/fp/sha.mzpv";
        assert_eq!(store.head_object(key).await.expect("head"), None);
        assert_eq!(store.get_object(key, 1024).await.expect("get"), None);

        store
            .put_object(
                key,
                "application/octet-stream",
                Bytes::from_static(b"MZPV\x01\x00\x00abc"),
            )
            .await
            .expect("put");
        assert_eq!(store.head_object(key).await.expect("head"), Some(10));
        assert_eq!(
            store.get_object(key, 10).await.expect("get exact"),
            Some(Bytes::from_static(b"MZPV\x01\x00\x00abc"))
        );
        let err = store.get_object(key, 9).await.expect_err("too large");
        assert!(matches!(err, VaultError::ObjectTooLarge { max_bytes: 9 }));
    }

    #[tokio::test]
    async fn s3_vault_store_handles_put_head_stream_limits_and_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen_auth = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let srv_auth = Arc::clone(&seen_auth);

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let auth_log = Arc::clone(&srv_auth);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    for line in req.lines() {
                        if line.to_ascii_lowercase().starts_with("authorization:") {
                            auth_log.lock().expect("lock").push(line.to_string());
                        }
                    }

                    let response = if first_line.starts_with("PUT /mazbri-vault/v1/ok.mzpv") {
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec()
                    } else if first_line.starts_with("HEAD /mazbri-vault/v1/ok.mzpv") {
                        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\n"
                            .to_vec()
                    } else if first_line.starts_with("GET /mazbri-vault/v1/ok.mzpv") {
                        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
                            .to_vec()
                    } else if first_line.starts_with("GET /mazbri-vault/v1/chunked.mzpv") {
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n6\r\n123456\r\n6\r\n789012\r\n0\r\n\r\n".to_vec()
                    } else if first_line.starts_with("GET /mazbri-vault/v1/503.mzpv") {
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                    } else {
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec()
                    };
                    let _ = sock.write_all(&response).await;
                });
            }
        });

        let cfg = VaultConfig {
            endpoint: format!("http://{addr}"),
            region: "us-east-1".to_string(),
            bucket: "mazbri-vault".to_string(),
            access_key: "ak".to_string(),
            secret_key: "sk".to_string(),
            connect_timeout_secs: 2,
            request_timeout_secs: 5,
        };
        let client = S3VaultStore::new(cfg).expect("s3 client");

        client
            .put_object(
                "v1/ok.mzpv",
                "application/octet-stream",
                Bytes::from_static(b"hello"),
            )
            .await
            .expect("put");
        assert_eq!(
            client.head_object("v1/ok.mzpv").await.expect("head"),
            Some(5)
        );
        assert_eq!(
            client.get_object("v1/ok.mzpv", 16).await.expect("get"),
            Some(Bytes::from_static(b"hello"))
        );
        assert!(matches!(
            client.get_object("v1/ok.mzpv", 4).await,
            Err(VaultError::ObjectTooLarge { max_bytes: 4 })
        ));
        assert!(matches!(
            client.get_object("v1/chunked.mzpv", 8).await,
            Err(VaultError::ObjectTooLarge { max_bytes: 8 })
        ));
        assert_eq!(
            client.get_object("v1/missing.mzpv", 16).await.expect("404"),
            None
        );
        let err = client.get_object("v1/503.mzpv", 16).await.expect_err("503");
        assert!(err.is_transient());

        let auths = seen_auth.lock().expect("lock");
        assert!(!auths.is_empty());
        assert!(auths[0].contains("AWS4-HMAC-SHA256 Credential=ak/"));
    }
}
