//! Translation engine with 4 provider adapters, 6-layer anti-429 protection,
//! glossary/placeholder shielding, and local language detection.

pub mod circuit;
pub mod dedup;
pub mod error;
pub mod glossary;
pub mod lang;
pub mod pipeline;
pub mod protect;
pub mod providers;
pub mod rate_limit;
pub mod store;

pub use circuit::{
    AcquirePermit, CircuitBreaker, Clock, ProbeGuard, ProviderEnabled, SystemClock, TripReason,
    parse_retry_after,
};
pub use dedup::SingleFlight;
pub use error::EngineError;
pub use glossary::Glossary;
#[cfg(feature = "test-util")]
pub use lang::detect_language;
pub use lang::is_target_language;
pub use pipeline::{
    BatchTranslateItem, BatchTranslateRequest, BatchTranslateResult, PartialBatchOutcome,
    SkipTargetLang, TranslationEngine,
};
pub use protect::{Placeholder, ProtectedText, ProtectionStyle, RestoreResult, protect, restore};
pub use providers::{TranslateMode, TranslationProvider, build_provider, detect_captcha_html};
pub use rate_limit::{RateLimitPermit, RateLimiter};
pub use store::{BoxFuture, NoopStore, StoreEntry, StoreKey, StoreKeyRef, TranslationStore};
