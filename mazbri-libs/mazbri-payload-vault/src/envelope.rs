use crate::VaultError;
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use mazbri_core::RootMaterialKeyring;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::io::{Cursor, Read, Write};

/// `MZPV` 4-byte binary magic header.
pub const ENVELOPE_MAGIC: &[u8; 4] = b"MZPV";
/// Supported `MZPV` format version.
pub const ENVELOPE_VERSION: u8 = 0x01;
/// Shared public pool scope sentinel.
pub const SHARED_SCOPE_KEY: &str = "__shared__";

const HEADER_FIXED_LEN: usize = 7;

const DOMAIN_AUDIT: &str = "payload_vault:audit";
const DOMAIN_SNAPSHOT: &str = "payload_vault:snapshot";
const DOMAIN_REPORT: &str = "payload_vault:report";
const DOMAIN_INLINE: &str = "payload_vault:inline";

/// Encryption mode stored in byte 5 (0-indexed) of the `MZPV\x01` frame header.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VaultEncryptionMode {
    Plain = 0,
    TenantSealed = 1,
    PlatformSealed = 2,
}

impl VaultEncryptionMode {
    /// Parses a wire byte into [`VaultEncryptionMode`].
    ///
    /// # Errors
    ///
    /// Returns [`VaultError::InvalidEnvelope`] for unrecognized mode bytes.
    pub fn from_u8(byte: u8) -> Result<Self, VaultError> {
        match byte {
            0 => Ok(Self::Plain),
            1 => Ok(Self::TenantSealed),
            2 => Ok(Self::PlatformSealed),
            other => Err(VaultError::InvalidEnvelope(format!(
                "unsupported encryption_mode byte {other}"
            ))),
        }
    }

    /// Parses a string mode name (`"plain"`, `"tenant_sealed"`, `"platform_sealed"`).
    ///
    /// # Errors
    ///
    /// Returns [`VaultError::InvalidConfig`] for unknown mode strings.
    pub fn parse(raw: &str) -> Result<Self, VaultError> {
        match raw.trim() {
            "plain" => Ok(Self::Plain),
            "tenant_sealed" => Ok(Self::TenantSealed),
            "platform_sealed" => Ok(Self::PlatformSealed),
            other => Err(VaultError::InvalidConfig(format!(
                "unknown vault_encryption '{other}'"
            ))),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::TenantSealed => "tenant_sealed",
            Self::PlatformSealed => "platform_sealed",
        }
    }
}

/// Deterministic AAD context binding sealed `MZPV\x01` frames to their exact domain, scope, and key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultAadContext<'a> {
    /// `RustFS` request-level audit bundle: `tenant_id` must not be `"__shared__"`; `PlatformSealed` forbidden.
    Audit {
        tenant_id: &'a str,
        object_key: &'a str,
    },
    /// `RustFS` `>8 KiB` response snapshot (content-addressed object key).
    SnapshotVault {
        scope_key: &'a str,
        object_key: &'a str,
    },
    /// `RustFS` `<=32 MiB` PDF report original.
    ReportPdf {
        scope_key: &'a str,
        object_key: &'a str,
    },
    /// `PostgreSQL` `payload_snapshots.inline_body` `<=8 KiB` inline payload.
    SnapshotInline {
        scope_key: &'a str,
        product_id: &'a str,
        biz_fingerprint: &'a str,
    },
}

struct ResolvedAad<'a> {
    domain: &'static str,
    tenant_or_scope: &'a str,
    storage_key: Cow<'a, str>,
}

fn resolve_and_validate_aad(
    mode: VaultEncryptionMode,
    ctx: VaultAadContext<'_>,
) -> Result<ResolvedAad<'_>, VaultError> {
    match ctx {
        VaultAadContext::Audit {
            tenant_id,
            object_key,
        } => {
            if tenant_id == SHARED_SCOPE_KEY || mode == VaultEncryptionMode::PlatformSealed {
                return Err(VaultError::ForbiddenSharedAudit(
                    "Audit envelope forbids '__shared__' scope and platform_sealed mode"
                        .to_string(),
                ));
            }
            if tenant_id.trim().is_empty() || object_key.trim().is_empty() {
                return Err(VaultError::InvalidAadBinding(
                    "Audit tenant_id and object_key must be non-empty".to_string(),
                ));
            }
            Ok(ResolvedAad {
                domain: DOMAIN_AUDIT,
                tenant_or_scope: tenant_id,
                storage_key: Cow::Borrowed(object_key),
            })
        }
        VaultAadContext::SnapshotVault {
            scope_key,
            object_key,
        } => {
            validate_scope_mode_pair(mode, scope_key)?;
            if object_key.trim().is_empty() {
                return Err(VaultError::InvalidAadBinding(
                    "SnapshotVault object_key must be non-empty".to_string(),
                ));
            }
            Ok(ResolvedAad {
                domain: DOMAIN_SNAPSHOT,
                tenant_or_scope: scope_key,
                storage_key: Cow::Borrowed(object_key),
            })
        }
        VaultAadContext::ReportPdf {
            scope_key,
            object_key,
        } => {
            validate_scope_mode_pair(mode, scope_key)?;
            if object_key.trim().is_empty() {
                return Err(VaultError::InvalidAadBinding(
                    "ReportPdf object_key must be non-empty".to_string(),
                ));
            }
            Ok(ResolvedAad {
                domain: DOMAIN_REPORT,
                tenant_or_scope: scope_key,
                storage_key: Cow::Borrowed(object_key),
            })
        }
        VaultAadContext::SnapshotInline {
            scope_key,
            product_id,
            biz_fingerprint,
        } => {
            validate_scope_mode_pair(mode, scope_key)?;
            if product_id.trim().is_empty() || biz_fingerprint.trim().is_empty() {
                return Err(VaultError::InvalidAadBinding(
                    "SnapshotInline product_id and biz_fingerprint must be non-empty".to_string(),
                ));
            }
            Ok(ResolvedAad {
                domain: DOMAIN_INLINE,
                tenant_or_scope: scope_key,
                storage_key: Cow::Owned(format!(
                    "inline/{scope_key}/{product_id}/{biz_fingerprint}"
                )),
            })
        }
    }
}

fn validate_scope_mode_pair(mode: VaultEncryptionMode, scope_key: &str) -> Result<(), VaultError> {
    if scope_key.trim().is_empty() {
        return Err(VaultError::InvalidAadBinding(
            "scope_key must not be empty".to_string(),
        ));
    }
    match mode {
        VaultEncryptionMode::PlatformSealed if scope_key != SHARED_SCOPE_KEY => {
            Err(VaultError::InvalidAadBinding(format!(
                "platform_sealed requires scope_key='{SHARED_SCOPE_KEY}', got '{scope_key}'"
            )))
        }
        VaultEncryptionMode::TenantSealed if scope_key == SHARED_SCOPE_KEY => {
            Err(VaultError::InvalidAadBinding(format!(
                "tenant_sealed forbids scope_key='{SHARED_SCOPE_KEY}'"
            )))
        }
        _ => Ok(()),
    }
}

/// Parsed view of an `MZPV\x01` frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnvelopeHeader<'a> {
    pub mode: VaultEncryptionMode,
    pub key_version: &'a str,
    pub payload_blob: &'a [u8],
}

/// Parses and validates the `MZPV\x01` binary header without decrypting or decompressing.
///
/// # Errors
///
/// Returns [`VaultError::InvalidEnvelope`] if magic, version, mode, length, or UTF-8 `key_version` is invalid.
pub fn inspect_envelope_header(frame: &[u8]) -> Result<EnvelopeHeader<'_>, VaultError> {
    if frame.len() < HEADER_FIXED_LEN {
        return Err(VaultError::InvalidEnvelope(format!(
            "frame too short ({} bytes)",
            frame.len()
        )));
    }
    if &frame[0..4] != ENVELOPE_MAGIC {
        return Err(VaultError::InvalidEnvelope(
            "invalid magic bytes".to_string(),
        ));
    }
    if frame[4] != ENVELOPE_VERSION {
        return Err(VaultError::InvalidEnvelope(format!(
            "unsupported MZPV version {}",
            frame[4]
        )));
    }
    let mode = VaultEncryptionMode::from_u8(frame[5])?;
    let kv_len = usize::from(frame[6]);
    let payload_offset = HEADER_FIXED_LEN + kv_len;
    if frame.len() < payload_offset {
        return Err(VaultError::InvalidEnvelope(
            "truncated key_version in MZPV header".to_string(),
        ));
    }
    let key_version = std::str::from_utf8(&frame[HEADER_FIXED_LEN..payload_offset])
        .map_err(|_| VaultError::InvalidEnvelope("key_version is not valid UTF-8".to_string()))?;
    match mode {
        VaultEncryptionMode::Plain if !key_version.is_empty() => {
            return Err(VaultError::InvalidEnvelope(
                "plain mode must carry empty key_version".to_string(),
            ));
        }
        VaultEncryptionMode::TenantSealed | VaultEncryptionMode::PlatformSealed
            if key_version.is_empty() =>
        {
            return Err(VaultError::InvalidEnvelope(
                "sealed mode requires non-empty key_version".to_string(),
            ));
        }
        _ => {}
    }
    Ok(EnvelopeHeader {
        mode,
        key_version,
        payload_blob: &frame[payload_offset..],
    })
}

fn compress_zlib(plaintext: &[u8]) -> Result<Vec<u8>, VaultError> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder
        .write_all(plaintext)
        .map_err(|e| VaultError::Compression(e.to_string()))?;
    encoder
        .finish()
        .map_err(|e| VaultError::Compression(e.to_string()))
}

fn decompress_zlib_limited(
    compressed: &[u8],
    max_decompressed_bytes: usize,
) -> Result<Vec<u8>, VaultError> {
    let limit = u64::try_from(max_decompressed_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let decoder = ZlibDecoder::new(Cursor::new(compressed));
    let mut limited = decoder.take(limit);
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .map_err(|e| VaultError::Compression(e.to_string()))?;
    if out.len() > max_decompressed_bytes {
        return Err(VaultError::DecompressLimitExceeded {
            max_bytes: max_decompressed_bytes,
        });
    }
    Ok(out)
}

/// Compresses and optionally seals `plaintext` into an `MZPV\x01` binary envelope.
///
/// # Errors
///
/// Returns [`VaultError`] if `(mode, aad_ctx)` is invalid, `keyring` is missing for a sealed mode,
/// compression fails, or AEAD sealing fails.
pub fn seal_envelope(
    keyring: Option<&RootMaterialKeyring>,
    mode: VaultEncryptionMode,
    aad_ctx: VaultAadContext<'_>,
    plaintext: &[u8],
) -> Result<Vec<u8>, VaultError> {
    let resolved = resolve_and_validate_aad(mode, aad_ctx)?;
    let compressed = compress_zlib(plaintext)?;

    let (key_version, payload_blob) = match mode {
        VaultEncryptionMode::Plain => (String::new(), compressed),
        VaultEncryptionMode::TenantSealed | VaultEncryptionMode::PlatformSealed => {
            let kr = keyring.ok_or(VaultError::KeyringNotInitialized)?;
            kr.seal_shared_store(
                resolved.domain,
                resolved.tenant_or_scope,
                &resolved.storage_key,
                &compressed,
            )
            .map_err(|e| VaultError::Crypto(e.to_string()))?
        }
    };

    let kv_bytes = key_version.as_bytes();
    let kv_len = u8::try_from(kv_bytes.len()).map_err(|_| {
        VaultError::InvalidEnvelope("key_version length exceeds 255 bytes".to_string())
    })?;

    let mut frame = Vec::with_capacity(HEADER_FIXED_LEN + kv_bytes.len() + payload_blob.len());
    frame.extend_from_slice(ENVELOPE_MAGIC);
    frame.push(ENVELOPE_VERSION);
    frame.push(mode as u8);
    frame.push(kv_len);
    frame.extend_from_slice(kv_bytes);
    frame.extend_from_slice(&payload_blob);
    Ok(frame)
}

/// Verifies header + `(mode, aad_ctx)` invariant, optionally decrypts, and stream-decompresses
/// an `MZPV\x01` frame up to `max_decompressed_bytes`.
///
/// # Errors
///
/// Returns [`VaultError::UnknownKeyVersion`] if a sealed frame's `key_version` is absent from `keyring`,
/// [`VaultError::DecompressLimitExceeded`] if decompressed output exceeds `max_decompressed_bytes`,
/// or another [`VaultError`] on header, binding, crypto, or zlib errors.
pub fn open_envelope(
    keyring: Option<&RootMaterialKeyring>,
    aad_ctx: VaultAadContext<'_>,
    frame: &[u8],
    max_decompressed_bytes: usize,
) -> Result<Vec<u8>, VaultError> {
    let header = inspect_envelope_header(frame)?;
    let resolved = resolve_and_validate_aad(header.mode, aad_ctx)?;

    match header.mode {
        VaultEncryptionMode::Plain => {
            decompress_zlib_limited(header.payload_blob, max_decompressed_bytes)
        }
        VaultEncryptionMode::TenantSealed | VaultEncryptionMode::PlatformSealed => {
            let kr = keyring
                .ok_or_else(|| VaultError::UnknownKeyVersion(header.key_version.to_string()))?;
            if !kr.has_key_version(header.key_version) {
                return Err(VaultError::UnknownKeyVersion(
                    header.key_version.to_string(),
                ));
            }
            let compressed = kr
                .open_shared_store(
                    header.key_version,
                    resolved.domain,
                    resolved.tenant_or_scope,
                    &resolved.storage_key,
                    header.payload_blob,
                )
                .map_err(|e| VaultError::Crypto(e.to_string()))?;
            decompress_zlib_limited(&compressed, max_decompressed_bytes)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyring_v1() -> RootMaterialKeyring {
        RootMaterialKeyring::from_raw_keys(
            Some("v1".to_string()),
            true,
            [("v1".to_string(), [0x11u8; 32])],
        )
        .expect("keyring v1")
    }

    fn keyring_v1_v2_grace() -> RootMaterialKeyring {
        // issuance_allowed=false simulates license grace period where current_key_version is None,
        // yet seal_version_for_shared_store still picks latest loaded version ("v2").
        RootMaterialKeyring::from_raw_keys(
            Some("v2".to_string()),
            false,
            [
                ("v1".to_string(), [0x11u8; 32]),
                ("v2".to_string(), [0x22u8; 32]),
            ],
        )
        .expect("keyring v1+v2 grace")
    }

    #[test]
    fn roundtrip_all_three_modes_and_grace_period_sealing() {
        let kr = keyring_v1();
        let payload = br#"{"hello":"mazbri","items":[1,2,3]}"#;

        let audit_ctx = VaultAadContext::Audit {
            tenant_id: "tenant-a",
            object_key: "v1/audit/tenant-a/8001/20261217/req-1_1.mzpv",
        };
        let plain_frame =
            seal_envelope(None, VaultEncryptionMode::Plain, audit_ctx, payload).expect("plain");
        assert_eq!(&plain_frame[0..7], b"MZPV\x01\x00\x00");
        assert_eq!(
            open_envelope(None, audit_ctx, &plain_frame, 1024).expect("open plain"),
            payload
        );

        let tenant_frame = seal_envelope(
            Some(&kr),
            VaultEncryptionMode::TenantSealed,
            audit_ctx,
            payload,
        )
        .expect("tenant sealed");
        assert_eq!(&tenant_frame[0..7], b"MZPV\x01\x01\x02");
        assert_eq!(&tenant_frame[7..9], b"v1");
        assert_eq!(
            open_envelope(Some(&kr), audit_ctx, &tenant_frame, 1024).expect("open tenant"),
            payload
        );

        let shared_ctx = VaultAadContext::SnapshotInline {
            scope_key: SHARED_SCOPE_KEY,
            product_id: "8000000001",
            biz_fingerprint: "abcd1234",
        };
        let kr_grace = keyring_v1_v2_grace();
        let platform_frame = seal_envelope(
            Some(&kr_grace),
            VaultEncryptionMode::PlatformSealed,
            shared_ctx,
            payload,
        )
        .expect("platform sealed in grace period");
        assert_eq!(&platform_frame[0..7], b"MZPV\x01\x02\x02");
        assert_eq!(&platform_frame[7..9], b"v2");
        assert_eq!(
            open_envelope(Some(&kr_grace), shared_ctx, &platform_frame, 1024)
                .expect("open platform"),
            payload
        );
    }

    #[test]
    fn rotation_decodes_older_key_version_and_unknown_version_errors() {
        let kr1 = keyring_v1();
        let kr12 = keyring_v1_v2_grace();
        let ctx = VaultAadContext::SnapshotVault {
            scope_key: "tenant-1",
            object_key: "v1/snapshots/tenant-1/8001/fp/sha.mzpv",
        };
        let sealed_v1 = seal_envelope(
            Some(&kr1),
            VaultEncryptionMode::TenantSealed,
            ctx,
            b"snap-v1",
        )
        .expect("seal v1");
        assert_eq!(
            open_envelope(Some(&kr12), ctx, &sealed_v1, 1024).expect("open v1 with v1+v2 keyring"),
            b"snap-v1"
        );

        let sealed_v2 = seal_envelope(
            Some(&kr12),
            VaultEncryptionMode::TenantSealed,
            ctx,
            b"snap-v2",
        )
        .expect("seal v2");
        let err = open_envelope(Some(&kr1), ctx, &sealed_v2, 1024).expect_err("v2 unknown in kr1");
        assert!(matches!(err, VaultError::UnknownKeyVersion(ref v) if v == "v2"));
    }

    #[test]
    fn audit_rejects_shared_scope_and_platform_sealed_on_seal_and_open() {
        let kr = keyring_v1();
        let shared_audit = VaultAadContext::Audit {
            tenant_id: SHARED_SCOPE_KEY,
            object_key: "v1/audit/__shared__/8001/20261217/r_1.mzpv",
        };
        assert!(matches!(
            seal_envelope(
                Some(&kr),
                VaultEncryptionMode::TenantSealed,
                shared_audit,
                b"x"
            ),
            Err(VaultError::ForbiddenSharedAudit(_))
        ));
        assert!(matches!(
            seal_envelope(None, VaultEncryptionMode::Plain, shared_audit, b"x"),
            Err(VaultError::ForbiddenSharedAudit(_))
        ));

        let tenant_audit = VaultAadContext::Audit {
            tenant_id: "tenant-1",
            object_key: "v1/audit/tenant-1/8001/20261217/r_1.mzpv",
        };
        assert!(matches!(
            seal_envelope(
                Some(&kr),
                VaultEncryptionMode::PlatformSealed,
                tenant_audit,
                b"x"
            ),
            Err(VaultError::ForbiddenSharedAudit(_))
        ));

        // Craft a valid PlatformSealed frame for SnapshotVault and try opening it with Audit context.
        let shared_snap = VaultAadContext::SnapshotVault {
            scope_key: SHARED_SCOPE_KEY,
            object_key: "v1/snapshots/__shared__/8001/fp/sha.mzpv",
        };
        let frame = seal_envelope(
            Some(&kr),
            VaultEncryptionMode::PlatformSealed,
            shared_snap,
            b"secret",
        )
        .expect("seal");
        assert!(matches!(
            open_envelope(Some(&kr), tenant_audit, &frame, 1024),
            Err(VaultError::ForbiddenSharedAudit(_))
        ));
    }

    #[test]
    fn aad_and_mode_scope_binding_tampering_are_rejected() {
        let kr = keyring_v1();

        let shared_inline = VaultAadContext::SnapshotInline {
            scope_key: SHARED_SCOPE_KEY,
            product_id: "8001",
            biz_fingerprint: "fp1",
        };
        assert!(matches!(
            seal_envelope(
                Some(&kr),
                VaultEncryptionMode::TenantSealed,
                shared_inline,
                b"x"
            ),
            Err(VaultError::InvalidAadBinding(_))
        ));

        let tenant_report = VaultAadContext::ReportPdf {
            scope_key: "tenant-1",
            object_key: "v1/reports/tenant-1/8001/fp1/pdfsha.mzpv",
        };
        assert!(matches!(
            seal_envelope(
                Some(&kr),
                VaultEncryptionMode::PlatformSealed,
                tenant_report,
                b"x"
            ),
            Err(VaultError::InvalidAadBinding(_))
        ));

        // Tamper frame header mode byte from PlatformSealed (2) to Plain (0) -> rejected.
        let mut frame = seal_envelope(
            Some(&kr),
            VaultEncryptionMode::PlatformSealed,
            shared_inline,
            b"hello",
        )
        .expect("seal");
        frame[5] = 0;
        assert!(open_envelope(Some(&kr), shared_inline, &frame, 1024).is_err());

        // Valid sealed frame opened with mismatched product_id or domain -> Crypto AAD failure.
        let good_frame = seal_envelope(
            Some(&kr),
            VaultEncryptionMode::PlatformSealed,
            shared_inline,
            b"hello",
        )
        .expect("seal");
        let wrong_product = VaultAadContext::SnapshotInline {
            scope_key: SHARED_SCOPE_KEY,
            product_id: "8002",
            biz_fingerprint: "fp1",
        };
        assert!(matches!(
            open_envelope(Some(&kr), wrong_product, &good_frame, 1024),
            Err(VaultError::Crypto(_))
        ));

        let wrong_domain = VaultAadContext::SnapshotVault {
            scope_key: SHARED_SCOPE_KEY,
            object_key: "inline/__shared__/8001/fp1",
        };
        assert!(matches!(
            open_envelope(Some(&kr), wrong_domain, &good_frame, 1024),
            Err(VaultError::Crypto(_))
        ));
    }

    #[test]
    fn decompression_bomb_is_blocked_at_max_decompressed_bytes() {
        let big = vec![b'A'; 128 * 1024];
        let ctx = VaultAadContext::SnapshotVault {
            scope_key: SHARED_SCOPE_KEY,
            object_key: "v1/snapshots/__shared__/8001/fp/sha.mzpv",
        };
        let frame = seal_envelope(None, VaultEncryptionMode::Plain, ctx, &big).expect("seal");
        assert!(frame.len() < 4096);

        let err = open_envelope(None, ctx, &frame, 4096).expect_err("must enforce limit");
        assert!(matches!(
            err,
            VaultError::DecompressLimitExceeded { max_bytes: 4096 }
        ));

        let exact = open_envelope(None, ctx, &frame, big.len()).expect("exact limit succeeds");
        assert_eq!(exact.len(), big.len());
    }

    fn assert_cross_tenant_aad_rejected(
        kr: &RootMaterialKeyring,
        payload: &[u8],
        same_ctx: VaultAadContext<'_>,
        other_same_key_ctx: VaultAadContext<'_>,
        other_tenant_key_ctx: VaultAadContext<'_>,
        wrong_domain_ctx: VaultAadContext<'_>,
    ) {
        let frame = seal_envelope(
            Some(kr),
            VaultEncryptionMode::TenantSealed,
            same_ctx,
            payload,
        )
        .expect("seal tenant-a");
        assert_eq!(
            open_envelope(Some(kr), same_ctx, &frame, 1024).expect("same tenant opens"),
            payload
        );
        assert!(matches!(
            open_envelope(Some(kr), other_same_key_ctx, &frame, 1024),
            Err(VaultError::Crypto(_))
        ));
        assert!(matches!(
            open_envelope(Some(kr), other_tenant_key_ctx, &frame, 1024),
            Err(VaultError::Crypto(_))
        ));
        assert!(matches!(
            open_envelope(Some(kr), wrong_domain_ctx, &frame, 1024),
            Err(VaultError::Crypto(_))
        ));
    }

    #[test]
    fn cross_tenant_aad_mismatch_is_rejected_across_audit_snapshot_and_report_pdf() {
        let kr = keyring_v1();
        let payload = b"sensitive-tenant-a-payload";

        let audit_key_alpha = "v1/audit/tenant-a/8001/20261217/req-1_1.mzpv";
        let audit_key_beta = "v1/audit/tenant-b/8001/20261217/req-1_1.mzpv";
        assert_cross_tenant_aad_rejected(
            &kr,
            payload,
            VaultAadContext::Audit {
                tenant_id: "tenant-a",
                object_key: audit_key_alpha,
            },
            VaultAadContext::Audit {
                tenant_id: "tenant-b",
                object_key: audit_key_alpha,
            },
            VaultAadContext::Audit {
                tenant_id: "tenant-b",
                object_key: audit_key_beta,
            },
            VaultAadContext::SnapshotVault {
                scope_key: "tenant-a",
                object_key: audit_key_alpha,
            },
        );

        let snap_key_alpha = "v1/snapshots/tenant-a/8001/fp1/sha1.mzpv";
        let snap_key_beta = "v1/snapshots/tenant-b/8001/fp1/sha1.mzpv";
        assert_cross_tenant_aad_rejected(
            &kr,
            payload,
            VaultAadContext::SnapshotVault {
                scope_key: "tenant-a",
                object_key: snap_key_alpha,
            },
            VaultAadContext::SnapshotVault {
                scope_key: "tenant-b",
                object_key: snap_key_alpha,
            },
            VaultAadContext::SnapshotVault {
                scope_key: "tenant-b",
                object_key: snap_key_beta,
            },
            VaultAadContext::ReportPdf {
                scope_key: "tenant-a",
                object_key: snap_key_alpha,
            },
        );

        let pdf_key_alpha = "v1/reports/tenant-a/8001/fp1/pdf1.mzpv";
        let pdf_key_beta = "v1/reports/tenant-b/8001/fp1/pdf1.mzpv";
        assert_cross_tenant_aad_rejected(
            &kr,
            payload,
            VaultAadContext::ReportPdf {
                scope_key: "tenant-a",
                object_key: pdf_key_alpha,
            },
            VaultAadContext::ReportPdf {
                scope_key: "tenant-b",
                object_key: pdf_key_alpha,
            },
            VaultAadContext::ReportPdf {
                scope_key: "tenant-b",
                object_key: pdf_key_beta,
            },
            VaultAadContext::Audit {
                tenant_id: "tenant-a",
                object_key: pdf_key_alpha,
            },
        );
    }
}
