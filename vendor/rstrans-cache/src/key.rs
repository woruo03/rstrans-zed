//! Collision-resistant cache key construction using length-prefixed BLAKE3 hashing.

use std::borrow::Cow;

/// Identifies a unique cached translation entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CacheKey {
    /// Translation provider identifier (e.g. `"google2"`, `"bing"`).
    pub provider_id: String,
    /// Fingerprint of provider connection/model settings (e.g. model, base URL, mirror).
    pub provider_fingerprint: String,
    /// Source language code or `"auto"`.
    pub source_lang: String,
    /// Target language code (e.g. `"zh-CN"`, `"en"`).
    pub target_lang: String,
    /// Translation mode discriminator (e.g. `"standard"`, `"varname"`).
    pub mode: String,
    /// Stable hash of the active glossary configuration.
    pub glossary_hash: String,
    /// Source text to be translated.
    pub text: String,
}

impl CacheKey {
    /// Construct a new cache key with empty `provider_fingerprint` and `glossary_hash`.
    #[must_use]
    pub fn new(
        provider_id: &str,
        source_lang: &str,
        target_lang: &str,
        mode: &str,
        text: &str,
    ) -> Self {
        Self {
            provider_id: provider_id.to_owned(),
            provider_fingerprint: String::new(),
            source_lang: source_lang.to_owned(),
            target_lang: target_lang.to_owned(),
            mode: mode.to_owned(),
            glossary_hash: String::new(),
            text: text.to_owned(),
        }
    }

    /// Attach a provider configuration fingerprint (e.g. model/base URL/mirror hash).
    #[must_use]
    pub fn with_provider_fingerprint(mut self, fingerprint: &str) -> Self {
        fingerprint.clone_into(&mut self.provider_fingerprint);
        self
    }

    /// Attach a glossary configuration hash.
    #[must_use]
    pub fn with_glossary_hash(mut self, glossary_hash: &str) -> Self {
        glossary_hash.clone_into(&mut self.glossary_hash);
        self
    }

    /// Compute a lowercase hex BLAKE3 digest using length-prefixed field encoding.
    ///
    /// Length-prefixing each component guarantees that moving characters across
    /// field boundaries never produces the same hash input. Language tags are
    /// trimmed and canonicalized (BCP-47 ASCII casing, `_` normalized to `-`).
    #[must_use]
    pub fn digest(&self) -> String {
        let source_lang = normalize_lang(&self.source_lang);
        let target_lang = normalize_lang(&self.target_lang);
        let normalized_text = normalize_text(&self.text);

        let mut hasher = blake3::Hasher::new();
        update_len_prefixed(&mut hasher, &self.provider_id);
        update_len_prefixed(&mut hasher, &self.provider_fingerprint);
        update_len_prefixed(&mut hasher, &source_lang);
        update_len_prefixed(&mut hasher, &target_lang);
        update_len_prefixed(&mut hasher, &self.mode);
        update_len_prefixed(&mut hasher, &self.glossary_hash);
        update_len_prefixed(&mut hasher, &normalized_text);
        hasher.finalize().to_hex().to_string()
    }
}

/// Normalize line endings to `\n` and trim outer whitespace without altering internal spacing.
pub(crate) fn normalize_text(text: &str) -> Cow<'_, str> {
    let trimmed = text.trim();
    if trimmed.contains('\r') {
        Cow::Owned(trimmed.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(trimmed)
    }
}

/// Trim outer whitespace and canonicalize BCP-47-style ASCII casing and `-` separators.
pub(crate) fn normalize_lang(lang: &str) -> String {
    let trimmed = lang.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let mut out = String::with_capacity(trimmed.len());
    for (idx, subtag) in trimmed.split(['-', '_']).enumerate() {
        if idx > 0 {
            out.push('-');
        }
        if idx == 0 {
            out.extend(subtag.chars().map(|ch| ch.to_ascii_lowercase()));
        } else if subtag.len() == 2 && subtag.is_ascii() {
            out.extend(subtag.chars().map(|ch| ch.to_ascii_uppercase()));
        } else if subtag.len() == 4 && subtag.is_ascii() {
            for (pos, ch) in subtag.chars().enumerate() {
                if pos == 0 {
                    out.push(ch.to_ascii_uppercase());
                } else {
                    out.push(ch.to_ascii_lowercase());
                }
            }
        } else {
            out.extend(subtag.chars().map(|ch| ch.to_ascii_lowercase()));
        }
    }
    out
}

fn update_len_prefixed(hasher: &mut blake3::Hasher, value: &str) {
    let len = u64::try_from(value.len()).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
    hasher.update(value.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_is_deterministic_hex() {
        let key = CacheKey::new("google2", "en", "zh-CN", "standard", "hello world");
        let d1 = key.digest();
        let d2 = key.digest();
        assert_eq!(d1, d2, "digest must be deterministic");
        assert_eq!(d1.len(), 64, "blake3 hex digest must be 64 characters");
    }

    #[test]
    fn digest_avoids_boundary_collisions() {
        let keys = [
            CacheKey::new("ab", "c", "d", "e", "fg"),
            CacheKey::new("a", "bc", "d", "e", "fg"),
            CacheKey::new("a", "b", "cd", "e", "fg"),
            CacheKey::new("a", "b", "c", "de", "fg"),
            CacheKey::new("a", "b", "c", "d", "efg"),
            CacheKey::new("a", "b", "c", "d", "e\0fg"),
            CacheKey::new("a", "b", "c", "d", "efg").with_provider_fingerprint("fp1"),
            CacheKey::new("a", "b", "c", "d", "efg").with_glossary_hash("gh1"),
            CacheKey::new("a", "b", "c", "d", "efg")
                .with_provider_fingerprint("f")
                .with_glossary_hash("p1"),
            CacheKey::new("a", "b", "c", "d", "efg")
                .with_provider_fingerprint("fp")
                .with_glossary_hash("1"),
        ];
        let digests: Vec<String> = keys.iter().map(CacheKey::digest).collect();
        for i in 0..digests.len() {
            for j in (i + 1)..digests.len() {
                assert_ne!(
                    digests[i], digests[j],
                    "distinct field splits {i} and {j} must not collide"
                );
            }
        }
    }

    #[test]
    fn digest_normalizes_crlf_and_outer_whitespace() {
        let lf = CacheKey::new("google2", "en", "zh-CN", "standard", "line1\nline2");
        let crlf = CacheKey::new("google2", "en", "zh-CN", "standard", "  line1\r\nline2  \n");
        let cr = CacheKey::new("google2", "en", "zh-CN", "standard", "\tline1\rline2\r");
        assert_eq!(
            lf.digest(),
            crlf.digest(),
            "CRLF and outer whitespace must match LF"
        );
        assert_eq!(
            lf.digest(),
            cr.digest(),
            "CR and outer whitespace must match LF"
        );

        let indented = CacheKey::new("google2", "en", "zh-CN", "standard", "line1\n  line2");
        assert_ne!(
            lf.digest(),
            indented.digest(),
            "internal whitespace differences must remain distinct"
        );
    }

    #[test]
    fn digest_normalizes_language_tags_and_separates_provider_fingerprint() {
        let canonical = CacheKey::new("openai", "en", "zh-CN", "standard", "hello");
        let variant = CacheKey::new("openai", "  EN ", "zh_cn", "standard", "hello");
        assert_eq!(
            canonical.digest(),
            variant.digest(),
            "language tags must normalize case, separators, and whitespace"
        );

        assert_eq!(
            normalize_lang("zh-hans-cn"),
            "zh-Hans-CN",
            "script subtag should be titlecased and region uppercased"
        );

        let model_a = canonical.clone().with_provider_fingerprint("gpt-4o-mini");
        let model_b = canonical.with_provider_fingerprint("gpt-4o");
        assert_ne!(
            model_a.digest(),
            model_b.digest(),
            "different provider fingerprints must yield distinct digests"
        );
    }
}
