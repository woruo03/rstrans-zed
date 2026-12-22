//! Collision-resistant cache key construction using length-prefixed BLAKE3 hashing.

use std::borrow::Cow;

/// Borrowed view of a cache key enabling zero-allocation BLAKE3 hashing and L1 lookups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheKeyRef<'a> {
    /// Translation provider identifier (e.g. `"google2"`, `"bing"`).
    pub provider_id: &'a str,
    /// Fingerprint of provider connection/model settings (e.g. model, base URL, mirror).
    pub provider_fingerprint: &'a str,
    /// Source language code or `"auto"`.
    pub source_lang: &'a str,
    /// Target language code (e.g. `"zh-CN"`, `"en"`).
    pub target_lang: &'a str,
    /// Translation mode discriminator (e.g. `"standard"`, `"varname"`).
    pub mode: &'a str,
    /// Stable hash of the active glossary configuration.
    pub glossary_hash: &'a str,
    /// Source text to be translated.
    pub text: &'a str,
}

impl<'a> CacheKeyRef<'a> {
    /// Construct a new borrowed cache key with empty `provider_fingerprint` and `glossary_hash`.
    #[must_use]
    pub const fn new(
        provider_id: &'a str,
        source_lang: &'a str,
        target_lang: &'a str,
        mode: &'a str,
        text: &'a str,
    ) -> Self {
        Self {
            provider_id,
            provider_fingerprint: "",
            source_lang,
            target_lang,
            mode,
            glossary_hash: "",
            text,
        }
    }

    /// Attach a provider configuration fingerprint (e.g. model/base URL/mirror hash).
    #[must_use]
    pub const fn with_provider_fingerprint(mut self, fp: &'a str) -> Self {
        self.provider_fingerprint = fp;
        self
    }

    /// Attach a glossary configuration hash.
    #[must_use]
    pub const fn with_glossary_hash(mut self, hash: &'a str) -> Self {
        self.glossary_hash = hash;
        self
    }

    /// Compute the stack-allocated BLAKE3 digest hash using length-prefixed field encoding.
    ///
    /// Callers can convert the returned [`blake3::Hash`] with `.to_hex()` on the stack to
    /// probe L1 without heap allocations. Language tags are streamed directly into the
    /// hasher without allocating intermediate `String`s.
    #[must_use]
    pub fn digest_hash(&self) -> blake3::Hash {
        let normalized_text = normalize_text(self.text);

        let mut hasher = blake3::Hasher::new();
        update_len_prefixed(&mut hasher, self.provider_id);
        update_len_prefixed(&mut hasher, self.provider_fingerprint);
        update_len_prefixed_lang(&mut hasher, self.source_lang);
        update_len_prefixed_lang(&mut hasher, self.target_lang);
        update_len_prefixed(&mut hasher, self.mode);
        update_len_prefixed(&mut hasher, self.glossary_hash);
        update_len_prefixed(&mut hasher, &normalized_text);
        hasher.finalize()
    }

    /// Compute a lowercase hex BLAKE3 digest string using length-prefixed field encoding.
    #[must_use]
    pub fn digest(&self) -> String {
        self.digest_hash().to_hex().to_string()
    }
}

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

    /// Borrow this owned key as a [`CacheKeyRef`].
    #[must_use]
    pub fn as_ref_key(&self) -> CacheKeyRef<'_> {
        CacheKeyRef {
            provider_id: &self.provider_id,
            provider_fingerprint: &self.provider_fingerprint,
            source_lang: &self.source_lang,
            target_lang: &self.target_lang,
            mode: &self.mode,
            glossary_hash: &self.glossary_hash,
            text: &self.text,
        }
    }

    /// Compute the stack-allocated BLAKE3 digest hash using length-prefixed field encoding.
    #[must_use]
    pub fn digest_hash(&self) -> blake3::Hash {
        self.as_ref_key().digest_hash()
    }

    /// Compute a lowercase hex BLAKE3 digest using length-prefixed field encoding.
    ///
    /// Length-prefixing each component guarantees that moving characters across
    /// field boundaries never produces the same hash input. Language tags are
    /// trimmed and canonicalized (BCP-47 ASCII casing, `_` normalized to `-`).
    #[must_use]
    pub fn digest(&self) -> String {
        self.as_ref_key().digest()
    }
}

/// Normalize line endings to `\n` and trim outer whitespace in a single pass.
pub(crate) fn normalize_text(text: &str) -> Cow<'_, str> {
    let trimmed = text.trim();
    let Some(first_cr) = trimmed.find('\r') else {
        return Cow::Borrowed(trimmed);
    };

    let mut out = String::with_capacity(trimmed.len());
    out.push_str(&trimmed[..first_cr]);
    out.push('\n');
    let after = &trimmed[first_cr + 1..];
    let mut rest = after.strip_prefix('\n').unwrap_or(after);
    while let Some(pos) = rest.find('\r') {
        out.push_str(&rest[..pos]);
        out.push('\n');
        let next = &rest[pos + 1..];
        rest = next.strip_prefix('\n').unwrap_or(next);
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// Stream a trimmed and BCP-47-normalized language tag as byte slices without allocating.
///
/// Every ASCII transformation and `_` -> `-` substitution preserves byte length,
/// so the total emitted length always equals `lang.trim().len()`.
fn write_normalized_lang(lang: &str, mut write: impl FnMut(&[u8])) {
    let trimmed = lang.trim();
    if trimmed.is_empty() {
        return;
    }

    let mut buf = [0_u8; 64];
    let mut buf_len = 0_usize;

    let mut push_bytes = |bytes: &[u8]| {
        if bytes.len() > buf.len() - buf_len {
            if buf_len > 0 {
                write(&buf[..buf_len]);
                buf_len = 0;
            }
            if bytes.len() >= buf.len() {
                write(bytes);
                return;
            }
        }
        buf[buf_len..buf_len + bytes.len()].copy_from_slice(bytes);
        buf_len += bytes.len();
    };

    for (idx, subtag) in trimmed.split(['-', '_']).enumerate() {
        if idx > 0 {
            push_bytes(b"-");
        }
        if idx == 0 {
            for &b in subtag.as_bytes() {
                let mapped = b.to_ascii_lowercase();
                push_bytes(std::slice::from_ref(&mapped));
            }
        } else if subtag.len() == 2 && subtag.is_ascii() {
            for &b in subtag.as_bytes() {
                let mapped = b.to_ascii_uppercase();
                push_bytes(std::slice::from_ref(&mapped));
            }
        } else if subtag.len() == 4 && subtag.is_ascii() {
            for (pos, &b) in subtag.as_bytes().iter().enumerate() {
                let mapped = if pos == 0 {
                    b.to_ascii_uppercase()
                } else {
                    b.to_ascii_lowercase()
                };
                push_bytes(std::slice::from_ref(&mapped));
            }
        } else {
            for &b in subtag.as_bytes() {
                let mapped = b.to_ascii_lowercase();
                push_bytes(std::slice::from_ref(&mapped));
            }
        }
    }

    if buf_len > 0 {
        write(&buf[..buf_len]);
    }
}

/// Trim outer whitespace and canonicalize BCP-47-style ASCII casing and `-` separators.
#[cfg(test)]
pub(crate) fn normalize_lang(lang: &str) -> String {
    let trimmed = lang.trim();
    let mut out = Vec::with_capacity(trimmed.len());
    write_normalized_lang(trimmed, |bytes| {
        out.extend_from_slice(bytes);
    });
    String::from_utf8(out).expect("normalized language tag must remain valid UTF-8")
}

fn update_len_prefixed_lang(hasher: &mut blake3::Hasher, lang: &str) {
    let trimmed = lang.trim();
    let len = u64::try_from(trimmed.len()).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
    write_normalized_lang(trimmed, |bytes| {
        hasher.update(bytes);
    });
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

    #[test]
    fn cache_key_ref_matches_owned_cache_key_digest() {
        let owned = CacheKey::new("openai", "  EN ", "zh_hans_cn", "standard", "  a\r\nb\rc  ")
            .with_provider_fingerprint("gpt-4o-mini")
            .with_glossary_hash("g-123");
        let borrowed =
            CacheKeyRef::new("openai", "  EN ", "zh_hans_cn", "standard", "  a\r\nb\rc  ")
                .with_provider_fingerprint("gpt-4o-mini")
                .with_glossary_hash("g-123");

        assert_eq!(
            owned.digest_hash(),
            borrowed.digest_hash(),
            "CacheKey and CacheKeyRef must produce identical BLAKE3 hashes"
        );
        assert_eq!(
            owned.digest(),
            borrowed.digest(),
            "CacheKey and CacheKeyRef must produce identical hex digests"
        );
        assert_eq!(
            owned.as_ref_key(),
            borrowed,
            "as_ref_key must match manually constructed CacheKeyRef"
        );
    }
}
