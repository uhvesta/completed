//! Security and privacy boundary primitives for `tabd`.

pub mod consent;
pub mod ignore;
pub mod output_validator;
pub mod quota;
pub mod safety_flagger;
pub mod secrets;

pub use consent::{
    is_loopback_url, validate_local_only_url, ConsentError, ConsentRecord, ConsentStore,
};
pub use ignore::{
    IgnorePolicy, IgnorePolicyError, IgnoreReason, DEFAULT_MAX_FILE_BYTES,
    MAX_UNMINIFIED_LINE_CHARS,
};
pub use output_validator::{OfferedRange, OutputValidationError, OutputValidator};
pub use quota::{QuotaExceeded, QuotaLimitKind, QuotaLimits, QuotaSnapshot, QuotaTracker};
pub use safety_flagger::SafetyFlagger;
pub use secrets::{DefaultSecretGuard, SecretBlockedError, SecretGuard};
