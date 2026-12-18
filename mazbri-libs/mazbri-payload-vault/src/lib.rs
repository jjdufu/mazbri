pub mod archive;
pub mod config;
pub mod envelope;
pub mod keyring;
pub mod s3;

use thiserror::Error;

pub use archive::{
    AttachmentManifestEntry, AuditArchiveBundle, ExtractedDataUriAttachment, PayloadArchiveEvent,
    SnapshotCaptureSpec, build_audit_object_key, build_report_pdf_object_key,
    build_snapshot_object_key, compute_snapshot_redis_ttl_secs, extract_data_uri_attachments,
    partition_for, sanitize_audit_headers, sha256_hex,
};
pub use config::VaultConfig;
pub use envelope::{
    ENVELOPE_MAGIC, ENVELOPE_VERSION, SHARED_SCOPE_KEY, VaultAadContext, VaultEncryptionMode,
    inspect_envelope_header, open_envelope, seal_envelope,
};
pub use keyring::KeyringProvider;
pub use s3::{InMemoryVaultStore, PayloadVaultStore, S3VaultStore};

/// Unified error type for `mazbri-payload-vault`.
#[derive(Debug, Error)]
pub enum VaultError {
    #[error("invalid vault configuration: {0}")]
    InvalidConfig(String),
    #[error("invalid MZPV envelope: {0}")]
    InvalidEnvelope(String),
    #[error("forbidden shared audit context: {0}")]
    ForbiddenSharedAudit(String),
    #[error("invalid AAD scope/mode binding: {0}")]
    InvalidAadBinding(String),
    #[error("compression or decompression failed: {0}")]
    Compression(String),
    #[error("decompressed payload exceeded limit of {max_bytes} bytes")]
    DecompressLimitExceeded { max_bytes: usize },
    #[error("root material keyring is not initialized")]
    KeyringNotInitialized,
    #[error("unknown root material key version '{0}'")]
    UnknownKeyVersion(String),
    #[error("keyring refresh failed: {0}")]
    KeyringRefresh(String),
    #[error("crypto operation failed: {0}")]
    Crypto(String),
    #[error("object exceeds max_bytes limit ({max_bytes})")]
    ObjectTooLarge { max_bytes: usize },
    #[error("storage backend error: {0}")]
    Storage(String),
    #[error("storage transient error: {0}")]
    TransientStorage(String),
    #[error("JSON or UTF-8 payload error: {0}")]
    InvalidPayload(String),
}

impl VaultError {
    /// Returns `true` when the failure is likely transient (network timeout, HTTP 408/429/5xx, etc.).
    #[must_use]
    pub const fn is_transient(&self) -> bool {
        matches!(self, Self::TransientStorage(_) | Self::KeyringRefresh(_))
    }
}
