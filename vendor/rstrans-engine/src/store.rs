//! Abstract translation cache trait decoupling the engine from `rstrans-cache`.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use crate::error::EngineError;
use crate::providers::TranslateMode;

/// Boxed, `Send` future alias used by dyn-safe async traits in this crate.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Borrowed view of a cache lookup key enabling zero-allocation `TranslationStore::get_batch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StoreKeyRef<'a> {
    /// Provider instance ID isolating cached translations per provider.
    pub provider_id: &'a str,
    /// Deterministic fingerprint of provider endpoint/model/auth/timeout settings.
    pub provider_fingerprint: &'a str,
    /// Original source text before placeholder masking.
    pub text: &'a str,
    /// Normalized source language code (e.g. `"auto"`, `"en"`).
    pub source_lang: &'a str,
    /// Normalized target language code (e.g. `"zh-CN"`, `"en"`).
    pub target_lang: &'a str,
    /// Stable hash of the active glossary configuration.
    pub glossary_hash: &'a str,
    /// Translation mode (`standard`).
    pub mode: TranslateMode,
}

impl StoreKeyRef<'_> {
    /// Compute a deterministic length-prefixed BLAKE3 hex key for flat key-value caches.
    #[cfg(feature = "test-util")]
    pub fn blake3_hex(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        update_len_prefixed(&mut hasher, self.provider_id.as_bytes());
        update_len_prefixed(&mut hasher, self.provider_fingerprint.as_bytes());
        update_len_prefixed_lang(&mut hasher, self.source_lang);
        update_len_prefixed_lang(&mut hasher, self.target_lang);
        update_len_prefixed(&mut hasher, self.glossary_hash.as_bytes());
        update_len_prefixed(&mut hasher, self.mode.as_str().as_bytes());
        update_len_prefixed(&mut hasher, self.text.as_bytes());
        hasher.finalize().to_hex().to_string()
    }
}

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
    /// Translation mode (`standard`).
    pub mode: TranslateMode,
}

impl StoreKey {
    /// Borrow this owned key as a [`StoreKeyRef`].
    pub fn as_ref(&self) -> StoreKeyRef<'_> {
        StoreKeyRef {
            provider_id: &self.provider_id,
            provider_fingerprint: &self.provider_fingerprint,
            text: &self.text,
            source_lang: &self.source_lang,
            target_lang: &self.target_lang,
            glossary_hash: &self.glossary_hash,
            mode: self.mode,
        }
    }

    /// Compute a deterministic length-prefixed BLAKE3 hex key for flat key-value caches.
    #[cfg(feature = "test-util")]
    pub fn blake3_hex(&self) -> String {
        self.as_ref().blake3_hex()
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
/// `rstrans-lsp`'s `CacheStoreAdapter` adapts `rstrans_cache::TranslationCache` to this trait.
pub trait TranslationStore: Send + Sync + fmt::Debug {
    /// Look up translations for `keys`, returning a vector aligned positionally with `keys`.
    fn get_batch<'a>(
        &'a self,
        keys: &'a [StoreKeyRef<'a>],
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
        keys: &'a [StoreKeyRef<'a>],
    ) -> BoxFuture<'a, Result<Vec<Option<String>>, EngineError>> {
        let len = keys.len();
        Box::pin(async move { Ok(vec![None; len]) })
    }

    fn put_batch(&self, _entries: Vec<StoreEntry>) -> BoxFuture<'_, Result<(), EngineError>> {
        Box::pin(async { Ok(()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lang_hash(tag: &str) -> blake3::Hash {
        let mut hasher = blake3::Hasher::new();
        update_len_prefixed_lang(&mut hasher, tag);
        hasher.finalize()
    }

    #[tokio::test]
    async fn store_key_ref_matches_owned_and_noop_store_returns_nones() {
        let k1 = StoreKey {
            provider_id: "p1".to_owned(),
            provider_fingerprint: "fp1".to_owned(),
            text: "Hello world".to_owned(),
            source_lang: "en".to_owned(),
            target_lang: "zh_CN".to_owned(),
            glossary_hash: "gh".to_owned(),
            mode: TranslateMode::Standard,
        };
        let borrowed = k1.as_ref();
        assert_eq!(borrowed.provider_id, k1.provider_id);
        assert_eq!(borrowed.provider_fingerprint, k1.provider_fingerprint);
        assert_eq!(borrowed.text, k1.text);
        assert_eq!(borrowed.source_lang, k1.source_lang);
        assert_eq!(borrowed.target_lang, k1.target_lang);
        assert_eq!(borrowed.glossary_hash, k1.glossary_hash);
        assert_eq!(borrowed.mode, k1.mode);

        assert_eq!(lang_hash(" zh_CN "), lang_hash("zh-cn"));
        assert_ne!(lang_hash("zh-cn"), lang_hash("en"));

        let mut k2 = k1.clone();
        k2.text = "Second".to_owned();
        let store = NoopStore;
        assert_eq!(
            store
                .get_batch(&[borrowed, k2.as_ref()])
                .await
                .expect("noop get_batch"),
            vec![None, None]
        );
        store
            .put_batch(vec![StoreEntry {
                key: k1,
                translation: "你好世界".to_owned(),
            }])
            .await
            .expect("noop put_batch");
    }

    #[test]
    fn update_len_prefixed_prevents_boundary_collisions_and_handles_long_lang_tags() {
        let hash_pair = |a: &str, b: &str| {
            let mut h = blake3::Hasher::new();
            update_len_prefixed(&mut h, a.as_bytes());
            update_len_prefixed(&mut h, b.as_bytes());
            h.finalize()
        };
        assert_ne!(hash_pair("ab", "c"), hash_pair("a", "bc"));
        assert_ne!(hash_pair("", "x"), hash_pair("x", ""));

        // Language tag exceeding the 64-byte stack chunk buffer in update_len_prefixed_lang.
        let long_upper = format!("  {}_{}  ", "EN".repeat(25), "US".repeat(25));
        let long_lower = format!("{}-{}", "en".repeat(25), "us".repeat(25));
        assert_eq!(lang_hash(&long_upper), lang_hash(&long_lower));
        assert_ne!(lang_hash(&long_lower), lang_hash("en-us"));
    }

    #[cfg(feature = "test-util")]
    #[test]
    fn store_key_and_ref_blake3_hex_match_and_isolate_every_field() {
        let base = StoreKey {
            provider_id: "p1".to_owned(),
            provider_fingerprint: "fp1".to_owned(),
            text: "hello".to_owned(),
            source_lang: "en_US".to_owned(),
            target_lang: "zh_CN".to_owned(),
            glossary_hash: "g1".to_owned(),
            mode: TranslateMode::Standard,
        };
        assert_eq!(base.blake3_hex(), base.as_ref().blake3_hex());

        let mut same_lang_norm = base.clone();
        same_lang_norm.source_lang = " en-us ".to_owned();
        same_lang_norm.target_lang = " ZH-cn ".to_owned();
        assert_eq!(base.blake3_hex(), same_lang_norm.blake3_hex());

        let mut diff_id = base.clone();
        diff_id.provider_id = "p2".to_owned();
        assert_ne!(base.blake3_hex(), diff_id.blake3_hex());

        let mut diff_glossary = base.clone();
        diff_glossary.glossary_hash = "g2".to_owned();
        assert_ne!(base.blake3_hex(), diff_glossary.blake3_hex());

        let mut diff_text = base.clone();
        diff_text.text = "hello!".to_owned();
        assert_ne!(base.blake3_hex(), diff_text.blake3_hex());

        // Boundary collision check between provider_id and provider_fingerprint.
        let mut shifted = base.clone();
        shifted.provider_id = "p1f".to_owned();
        shifted.provider_fingerprint = "p1".to_owned();
        assert_ne!(base.blake3_hex(), shifted.blake3_hex());
    }

    #[tokio::test]
    async fn noop_store_handles_empty_get_batch() {
        let store = NoopStore;
        let hits = store.get_batch(&[]).await.expect("empty noop get_batch");
        assert_eq!(hits, Vec::<Option<String>>::new());
    }
}
