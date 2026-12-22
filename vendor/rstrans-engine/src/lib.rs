//! Translation engine with 4 provider adapters, 6-layer anti-429 protection,
//! glossary/placeholder shielding, local language detection, and variable-name generation.

pub mod circuit;
pub mod dedup;
pub mod error;
pub mod glossary;
pub mod lang;
pub mod naming;
pub mod pipeline;
pub mod protect;
pub mod providers;
pub mod rate_limit;
pub mod store;

pub use circuit::{
    AcquirePermit, CircuitBreaker, CircuitState, Clock, ProbeGuard, ProviderEnabled, SystemClock,
    Transition, TripReason, parse_retry_after,
};
pub use dedup::SingleFlight;
pub use error::EngineError;
pub use glossary::{BUILTIN_TECH_DNT, Glossary};
pub use lang::{
    base_lang, detect_language, is_noise_text, is_target_language, resolve_bidirectional_target,
};
pub use naming::{format_words, generate_candidates};
pub use pipeline::{
    BatchTranslateItem, BatchTranslateRequest, BatchTranslateResult, PartialBatchOutcome,
    SkipTargetLang, TranslationEngine,
};
pub use protect::{Placeholder, ProtectedText, ProtectionStyle, RestoreResult, protect, restore};
pub use providers::{
    TranslateMode, TranslationProvider, build_http_client, build_provider, detect_captcha_html,
};
pub use rate_limit::{RateLimitPermit, RateLimiter};
pub use store::{BoxFuture, NoopStore, StoreEntry, StoreKey, TranslationStore};
