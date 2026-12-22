//! Abstract translation cache trait decoupling the engine from `rstrans-cache`.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use crate::error::EngineError;
use crate::providers::TranslateMode;

/// Boxed, `Send` future alias used by dyn-safe async traits in this crate.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Cache lookup key uniquely identifying a translatable segment and its effective settings.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StoreKey {
    /// Provider instance ID isolating cached translations per provider.
    pub provider_id: String,
    /// Deterministic fingerprint of provider endpoint/model/auth/timeout settings.
    pub provider_fingerprint: String,
    /// Original source text before placeholder masking.
    pub text: String,
    /// Normalized source language code (e.g. `"auto"`, `"en"`).
    pub source_lang: String,
    /// Normalized target language code (e.g. `"zh-CN"`, `"en"`).
    pub target_lang: String,
    /// Stable hash of the active glossary configuration.
    pub glossary_hash: String,
    /// Translation mode (`standard` or `varname`).
    pub mode: TranslateMode,
}

impl StoreKey {
    /// Compute a deterministic length-prefixed BLAKE3 hex key for flat key-value caches.
    #[cfg(feature = "test-util")]
    pub fn blake3_hex(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        update_len_prefixed(&mut hasher, self.provider_id.as_bytes());
        update_len_prefixed(&mut hasher, self.provider_fingerprint.as_bytes());
        update_len_prefixed_lang(&mut hasher, &self.source_lang);
        update_len_prefixed_lang(&mut hasher, &self.target_lang);
        update_len_prefixed(&mut hasher, self.glossary_hash.as_bytes());
        update_len_prefixed(&mut hasher, self.mode.as_str().as_bytes());
        update_len_prefixed(&mut hasher, self.text.as_bytes());
        hasher.finalize().to_hex().to_string()
    }
}

/// Feed a length-prefixed byte slice into a BLAKE3 hasher to prevent boundary collisions.
pub(crate) fn update_len_prefixed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
    hasher.update(bytes);
}

/// Feed a length-prefixed normalized BCP-47 language tag (`zh_CN` == `zh-cn`) into a BLAKE3
/// hasher without allocating.
pub(crate) fn update_len_prefixed_lang(hasher: &mut blake3::Hasher, lang: &str) {
    let trimmed = lang.trim();
    let len = u64::try_from(trimmed.len()).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
    let mut buf = [0u8; 64];
    for chunk in trimmed.as_bytes().chunks(buf.len()) {
        for (dst, &src) in buf.iter_mut().zip(chunk) {
            *dst = if src == b'_' {
                b'-'
            } else {
                src.to_ascii_lowercase()
            };
        }
        hasher.update(&buf[..chunk.len()]);
    }
}

/// Entry persisted into a [`TranslationStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreEntry {
    /// Cache key for this translation.
    pub key: StoreKey,
    /// Translated output text (with placeholders restored).
    pub translation: String,
}

/// Dyn-safe async persistence interface for caching translations.
///
/// `rstrans-daemon` adapts `rstrans_cache::TranslationCache` to this trait.
pub trait TranslationStore: Send + Sync + fmt::Debug {
    /// Look up translations for `keys`, returning a vector aligned positionally with `keys`.
    fn get_batch<'a>(
        &'a self,
        keys: &'a [StoreKey],
    ) -> BoxFuture<'a, Result<Vec<Option<String>>, EngineError>>;

    /// Persist a batch of owned translated entries.
    fn put_batch(&self, entries: Vec<StoreEntry>) -> BoxFuture<'_, Result<(), EngineError>>;
}

/// No-op [`TranslationStore`] implementation that always misses and discards writes.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopStore;

impl TranslationStore for NoopStore {
    fn get_batch<'a>(
        &'a self,
        keys: &'a [StoreKey],
    ) -> BoxFuture<'a, Result<Vec<Option<String>>, EngineError>> {
        let len = keys.len();
        Box::pin(async move { Ok(vec![None; len]) })
    }

    fn put_batch(&self, _entries: Vec<StoreEntry>) -> BoxFuture<'_, Result<(), EngineError>> {
        Box::pin(async { Ok(()) })
    }
}
