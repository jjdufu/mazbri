pub mod repository;
pub mod retry;
pub mod signer;
pub mod worker;

pub const CALLBACK_SECRET_AAD_OWNER_KIND: &str = "callback_subscription";
pub const CALLBACK_SECRET_AAD_FIELD_NAME: &str = "secret_key";

pub use retry::{
    MAX_BACKOFF_MULTIPLIER, MAX_CALLBACK_RETRIES, MAX_RETRY_DELAY_SECS, MIN_BACKOFF_MULTIPLIER,
    calculate_next_retry,
};
pub use signer::{generate_signature, validate_timestamp};
pub use worker::{
    CallbackSecretResolver, CallbackWorker, CallbackWorkerConfig, SecretResolveError,
};
