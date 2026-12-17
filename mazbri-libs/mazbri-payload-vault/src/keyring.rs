use crate::VaultError;
use crate::envelope::{self, VaultAadContext, VaultEncryptionMode, inspect_envelope_header};
use arc_swap::ArcSwapOption;
use mazbri_core::crypto::tenant_key::fetch_root_protection_keyring;
use mazbri_core::{RootMaterialKeyring, install_root_material_keyring};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const REFRESH_DEBOUNCE_WINDOW: Duration = Duration::from_secs(2);
const CERT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CERT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

struct KeyringProviderInner {
    keyring: ArcSwapOption<RootMaterialKeyring>,
    refresh_state: Mutex<Option<Instant>>,
    remote: Option<RemoteCertSource>,
}

struct RemoteCertSource {
    http_client: reqwest::Client,
    cert_service_url: String,
    cert_service_token: String,
}

/// Shared, hot-refreshable commercial root material keyring provider.
///
/// Supports lazy cold-start (`None` before commercial license import), single-flight
/// unknown-`key_version` refresh with a 2-second debounce window, external writeback via
/// [`Self::store`], synchronous invalidation via [`Self::invalidate`], and isolated static
/// injection via [`Self::from_static_keyring`] for parallel unit tests.
#[derive(Clone)]
pub struct KeyringProvider {
    inner: Arc<KeyringProviderInner>,
}

impl KeyringProvider {
    /// Creates a lazy remote-backed [`KeyringProvider`] targeting `cert-service`.
    ///
    /// Does not perform network I/O at construction time so control-plane services can start
    /// before a commercial license is imported.
    ///
    /// # Errors
    ///
    /// Returns [`VaultError::InvalidConfig`] if `cert_service_url` or `cert_service_token` is empty,
    /// or [`VaultError::KeyringRefresh`] if the internal HTTP client cannot be constructed.
    pub fn new(
        cert_service_url: impl Into<String>,
        cert_service_token: impl Into<String>,
    ) -> Result<Self, VaultError> {
        let cert_service_url = cert_service_url.into();
        let cert_service_token = cert_service_token.into();
        if cert_service_url.trim().is_empty() {
            return Err(VaultError::InvalidConfig(
                "cert_service_url must not be empty".to_string(),
            ));
        }
        if cert_service_token.trim().is_empty() {
            return Err(VaultError::InvalidConfig(
                "cert_service_token must not be empty".to_string(),
            ));
        }
        let http_client = mazbri_core::net::build_internal_http_client(
            CERT_REQUEST_TIMEOUT,
            CERT_CONNECT_TIMEOUT,
        )
        .map_err(|e| VaultError::KeyringRefresh(format!("build cert HTTP client failed: {e}")))?;

        Ok(Self {
            inner: Arc::new(KeyringProviderInner {
                keyring: ArcSwapOption::empty(),
                refresh_state: Mutex::new(None),
                remote: Some(RemoteCertSource {
                    http_client,
                    cert_service_url,
                    cert_service_token,
                }),
            }),
        })
    }

    /// Creates an isolated in-memory [`KeyringProvider`] without network backing or global side effects.
    #[must_use]
    pub fn from_static_keyring(keyring: RootMaterialKeyring) -> Self {
        Self {
            inner: Arc::new(KeyringProviderInner {
                keyring: ArcSwapOption::from_pointee(keyring),
                refresh_state: Mutex::new(None),
                remote: None,
            }),
        }
    }

    /// Returns the currently loaded keyring snapshot, if any.
    #[must_use]
    pub fn current(&self) -> Option<Arc<RootMaterialKeyring>> {
        self.inner.keyring.load_full()
    }

    /// Atomically replaces the cached keyring snapshot (e.g. from `TenantCryptoState` periodic refresh).
    pub fn store(&self, keyring: Arc<RootMaterialKeyring>) {
        self.inner.keyring.store(Some(keyring));
    }

    /// Atomically clears the cached keyring snapshot (e.g. on commercial license rotation or rekey).
    pub fn invalidate(&self) {
        self.inner.keyring.store(None);
    }

    /// Unconditionally fetches the latest root material keyring from `cert-service`, installs it
    /// into the process-wide keyring cache, and updates this provider.
    ///
    /// # Errors
    ///
    /// Returns [`VaultError::KeyringNotInitialized`] for static providers or [`VaultError::KeyringRefresh`]
    /// if fetching or decoding the keyring fails.
    pub async fn warm(&self) -> Result<Arc<RootMaterialKeyring>, VaultError> {
        let mut last_refresh = self.inner.refresh_state.lock().await;
        self.fetch_and_install_locked(&mut last_refresh).await
    }

    /// Seals `plaintext` into an `MZPV\x01` frame under `mode` and `aad_ctx`.
    ///
    /// # Errors
    ///
    /// Returns [`VaultError`] if `(mode, aad_ctx)` is invalid, the keyring cannot be initialized,
    /// compression fails, or AEAD sealing fails.
    pub async fn seal_envelope(
        &self,
        mode: VaultEncryptionMode,
        aad_ctx: VaultAadContext<'_>,
        plaintext: &[u8],
    ) -> Result<Vec<u8>, VaultError> {
        if mode == VaultEncryptionMode::Plain {
            return envelope::seal_envelope(None, mode, aad_ctx, plaintext);
        }
        let kr = match self.current() {
            Some(kr) => kr,
            None => self.refresh_if_needed(None).await?,
        };
        envelope::seal_envelope(Some(&kr), mode, aad_ctx, plaintext)
    }

    /// Opens an `MZPV\x01` frame under `aad_ctx` and `max_decompressed_bytes`.
    ///
    /// On an unknown `key_version`, triggers a single-flight debounced keyring refresh (2s window)
    /// and retries opening once.
    ///
    /// # Errors
    ///
    /// Returns [`VaultError`] if header parsing, AAD/scope validation, keyring lookup/refresh,
    /// AEAD decryption, or bounded decompression fails.
    pub async fn open_envelope(
        &self,
        aad_ctx: VaultAadContext<'_>,
        frame: &[u8],
        max_decompressed_bytes: usize,
    ) -> Result<Vec<u8>, VaultError> {
        let header = inspect_envelope_header(frame)?;
        if header.mode == VaultEncryptionMode::Plain {
            return envelope::open_envelope(None, aad_ctx, frame, max_decompressed_bytes);
        }

        if let Some(kr) = self.current() {
            match envelope::open_envelope(Some(&kr), aad_ctx, frame, max_decompressed_bytes) {
                Err(VaultError::UnknownKeyVersion(_)) => {}
                other => return other,
            }
        }

        let refreshed = self.refresh_if_needed(Some(header.key_version)).await?;
        envelope::open_envelope(Some(&refreshed), aad_ctx, frame, max_decompressed_bytes)
    }

    async fn refresh_if_needed(
        &self,
        required_key_version: Option<&str>,
    ) -> Result<Arc<RootMaterialKeyring>, VaultError> {
        let mut last_refresh = self.inner.refresh_state.lock().await;
        if let Some(current) = self.inner.keyring.load_full() {
            match required_key_version {
                Some(ver) if current.has_key_version(ver) => return Ok(current),
                None => return Ok(current),
                Some(ver) => {
                    if last_refresh.is_some_and(|ts| ts.elapsed() < REFRESH_DEBOUNCE_WINDOW) {
                        return Err(VaultError::UnknownKeyVersion(ver.to_string()));
                    }
                }
            }
        }
        self.fetch_and_install_locked(&mut last_refresh).await
    }

    async fn fetch_and_install_locked(
        &self,
        last_refresh: &mut Option<Instant>,
    ) -> Result<Arc<RootMaterialKeyring>, VaultError> {
        let Some(remote) = &self.inner.remote else {
            return Err(self
                .inner
                .keyring
                .load_full()
                .map_or(VaultError::KeyringNotInitialized, |_| {
                    VaultError::KeyringRefresh("static keyring has no remote source".to_string())
                }));
        };
        let protection = fetch_root_protection_keyring(
            &remote.http_client,
            &remote.cert_service_url,
            &remote.cert_service_token,
        )
        .await
        .map_err(|e| VaultError::KeyringRefresh(e.to_string()))?;

        let decoded = RootMaterialKeyring::from_protection_keyring(&protection)
            .map_err(|e| VaultError::KeyringRefresh(e.to_string()))?;
        let arc = install_root_material_keyring(decoded);
        self.inner.keyring.store(Some(Arc::clone(&arc)));
        *last_refresh = Some(Instant::now());
        Ok(arc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::envelope::SHARED_SCOPE_KEY;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use mazbri_core::crypto::tenant_key::{RootProtectionKeyring, RootProtectionMaterialBundle};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_cert_server(
        body_json: Arc<std::sync::RwLock<String>>,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let srv_hits = Arc::clone(&hits);

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let body = Arc::clone(&body_json);
                let cnt = Arc::clone(&srv_hits);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    cnt.fetch_add(1, Ordering::SeqCst);
                    let payload = body.read().expect("lock").clone();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), hits)
    }

    fn make_protection_json(current: &str, versions: &[(&str, [u8; 32])]) -> String {
        let materials: Vec<RootProtectionMaterialBundle> = versions
            .iter()
            .map(|(ver, key)| RootProtectionMaterialBundle {
                current_key_version: (*ver).to_string(),
                wrapping_key_id: format!("commercial-root-protection:key_password:{ver}"),
                master_key: STANDARD.encode(key),
                integrity_key: STANDARD.encode([0x99u8; 32]),
            })
            .collect();
        serde_json::to_string(&RootProtectionKeyring {
            current_key_version: Some(current.to_string()),
            issuance_allowed: true,
            materials,
        })
        .expect("serialize keyring")
    }

    #[tokio::test]
    async fn unknown_key_version_triggers_singleflight_hot_refresh_and_debounces() {
        let v1_key = [0x31u8; 32];
        let v2_key = [0x32u8; 32];
        let body_slot = Arc::new(std::sync::RwLock::new(make_protection_json(
            "v1",
            &[("v1", v1_key)],
        )));
        let (cert_url, hits) = spawn_mock_cert_server(Arc::clone(&body_slot)).await;

        let provider = KeyringProvider::new(&cert_url, "test-token").expect("provider");
        assert!(provider.current().is_none());

        // Cold-start seal lazily fetches v1.
        let ctx = VaultAadContext::SnapshotVault {
            scope_key: SHARED_SCOPE_KEY,
            object_key: "v1/snapshots/__shared__/8001/fp/sha.mzpv",
        };
        let frame_v1 = provider
            .seal_envelope(VaultEncryptionMode::PlatformSealed, ctx, b"hello-v1")
            .await
            .expect("seal v1");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Seal a frame with v2 using an isolated writer keyring.
        let writer = KeyringProvider::from_static_keyring(
            RootMaterialKeyring::from_raw_keys(
                Some("v2".to_string()),
                true,
                [("v2".to_string(), v2_key)],
            )
            .expect("writer kr"),
        );
        let frame_v2 = writer
            .seal_envelope(VaultEncryptionMode::PlatformSealed, ctx, b"hello-v2")
            .await
            .expect("seal v2");

        // Update mock cert-service to return v1 + v2, but wait >2s? Instead, test invalidate() +
        // unknown key_version! First let's verify debounce blocks immediate re-fetch for "v3"
        // right after warm().
        *body_slot.write().expect("lock") =
            make_protection_json("v2", &[("v1", v1_key), ("v2", v2_key)]);
        provider.warm().await.expect("warm v1+v2");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(
            provider
                .open_envelope(ctx, &frame_v1, 1024)
                .await
                .expect("v1"),
            b"hello-v1"
        );
        assert_eq!(
            provider
                .open_envelope(ctx, &frame_v2, 1024)
                .await
                .expect("v2"),
            b"hello-v2"
        );

        // Frame sealed with v3 immediately after warm() must be rejected without hitting cert-service
        // because of the 2-second debounce window.
        let writer_v3 = KeyringProvider::from_static_keyring(
            RootMaterialKeyring::from_raw_keys(
                Some("v3".to_string()),
                true,
                [("v3".to_string(), [0x33u8; 32])],
            )
            .expect("v3 kr"),
        );
        let frame_v3 = writer_v3
            .seal_envelope(VaultEncryptionMode::PlatformSealed, ctx, b"hello-v3")
            .await
            .expect("seal v3");
        let hits_before = hits.load(Ordering::SeqCst);
        let err = provider
            .open_envelope(ctx, &frame_v3, 1024)
            .await
            .expect_err("debounced unknown v3");
        assert!(matches!(err, VaultError::UnknownKeyVersion(ref v) if v == "v3"));
        assert_eq!(hits.load(Ordering::SeqCst), hits_before);

        // Calling invalidate() clears current keyring so the next open_envelope immediately refreshes.
        provider.invalidate();
        assert!(provider.current().is_none());
        *body_slot.write().expect("lock") =
            make_protection_json("v3", &[("v2", v2_key), ("v3", [0x33u8; 32])]);
        assert_eq!(
            provider
                .open_envelope(ctx, &frame_v3, 1024)
                .await
                .expect("open v3 after invalidate"),
            b"hello-v3"
        );
        assert_eq!(hits.load(Ordering::SeqCst), hits_before + 1);
    }
}
