//! Collision-resistant cache key construction using length-prefixed BLAKE3 hashing.

use std::borrow::Cow;

/// Opaque 32-byte BLAKE3 digest hash of a normalized translation cache key.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheHash(blake3::Hash);

impl CacheHash {
    /// Encode this digest as a 64-character lowercase hexadecimal string for SQLite storage.
    #[must_use]
    pub(crate) fn to_hex(self) -> String {
        self.0.to_hex().to_string()
    }

    /// Construct a deterministic [`CacheHash`] from raw bytes for unit tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn from_test_bytes(bytes: &[u8]) -> Self {
        Self(blake3::hash(bytes))
    }
}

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
    /// Translation mode discriminator (e.g. `"standard"`).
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

    /// Compute the opaque stack-allocated BLAKE3 digest hash using length-prefixed field encoding.
    ///
    /// The returned [`CacheHash`] can be stored in [`crate::CachePutOwned`] and is used directly
    /// as the L1 cache key without heap allocations. Language tags are streamed directly into the
    /// hasher without allocating intermediate `String`s.
    #[must_use]
    pub fn digest_hash(&self) -> CacheHash {
        let normalized_text = normalize_text(self.text);

        let mut hasher = blake3::Hasher::new();
        update_len_prefixed(&mut hasher, self.provider_id);
        update_len_prefixed(&mut hasher, self.provider_fingerprint);
        update_len_prefixed_lang(&mut hasher, self.source_lang);
        update_len_prefixed_lang(&mut hasher, self.target_lang);
        update_len_prefixed(&mut hasher, self.mode);
        update_len_prefixed(&mut hasher, self.glossary_hash);
        update_len_prefixed(&mut hasher, &normalized_text);
        CacheHash(hasher.finalize())
    }
}

/// Identifies a unique cached translation entry (used by unit tests).
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CacheKey {
    /// Translation provider identifier (e.g. `"google2"`, `"bing"`).
    pub(crate) provider_id: String,
    /// Fingerprint of provider connection/model settings (e.g. model, base URL, mirror).
    pub(crate) provider_fingerprint: String,
    /// Source language code or `"auto"`.
    pub(crate) source_lang: String,
    /// Target language code (e.g. `"zh-CN"`, `"en"`).
    pub(crate) target_lang: String,
    /// Translation mode discriminator (e.g. `"standard"`).
    pub(crate) mode: String,
    /// Stable hash of the active glossary configuration.
    pub(crate) glossary_hash: String,
    /// Source text to be translated.
    pub(crate) text: String,
}

#[cfg(test)]
impl CacheKey {
    /// Construct a new cache key with empty `provider_fingerprint` and `glossary_hash`.
    #[must_use]
    pub(crate) fn new(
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

    /// Borrow this owned key as a [`CacheKeyRef`].
    pub(crate) fn as_ref_key(&self) -> CacheKeyRef<'_> {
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

    fn with_provider_fingerprint(mut self, fingerprint: &str) -> Self {
        fingerprint.clone_into(&mut self.provider_fingerprint);
        self
    }

    fn with_glossary_hash(mut self, glossary_hash: &str) -> Self {
        glossary_hash.clone_into(&mut self.glossary_hash);
        self
    }

    fn digest(&self) -> String {
        self.as_ref_key().digest_hash().to_hex()
    }
}

/// Normalize line endings to `\n` and trim outer whitespace in a single pass.
fn normalize_text(text: &str) -> Cow<'_, str> {
    let trimmed = text.trim();
    let Some(first_cr) = trimmed.find('\r') else {
        return Cow::Borrowed(trimmed);
    };

    let mut out = String::with_capacity(trimmed.len());
    out.push_str(&trimmed[..first_cr]);
    let mut rest = &trimmed[first_cr..];
    while let Some(pos) = rest.find('\r') {
        out.push_str(&rest[..pos]);
        out.push('\n');
        let next = &rest[pos + 1..];
        rest = next.strip_prefix('\n').unwrap_or(next);
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// Stream a pre-trimmed, BCP-47-normalized language tag as byte slices without allocating.
///
/// Every ASCII transformation and `_` -> `-` substitution preserves byte length,
/// so the total emitted length always equals `trimmed.len()`.
fn write_normalized_lang(trimmed: &str, mut write: impl FnMut(&[u8])) {
    if trimmed.is_empty() {
        return;
    }

    let mut buf = [0_u8; 64];
    let mut buf_len = 0_usize;

    let mut push_byte = |b: u8| {
        if buf_len == buf.len() {
            write(&buf);
            buf_len = 0;
        }
        buf[buf_len] = b;
        buf_len += 1;
    };

    for (idx, subtag) in trimmed.split(['-', '_']).enumerate() {
        if idx > 0 {
            push_byte(b'-');
        }
        if idx > 0 && subtag.len() == 2 && subtag.is_ascii() {
            for &b in subtag.as_bytes() {
                push_byte(b.to_ascii_uppercase());
            }
        } else if idx > 0 && subtag.len() == 4 && subtag.is_ascii() {
            for (pos, &b) in subtag.as_bytes().iter().enumerate() {
                let mapped = if pos == 0 {
                    b.to_ascii_uppercase()
                } else {
                    b.to_ascii_lowercase()
                };
                push_byte(mapped);
            }
        } else {
            for &b in subtag.as_bytes() {
                push_byte(b.to_ascii_lowercase());
            }
        }
    }

    if buf_len > 0 {
        write(&buf[..buf_len]);
    }
}

/// Trim outer whitespace and canonicalize BCP-47-style ASCII casing and `-` separators.
#[cfg(test)]
fn normalize_lang(lang: &str) -> String {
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
            owned.as_ref_key().digest_hash(),
            borrowed.digest_hash(),
            "CacheKey and CacheKeyRef must produce identical BLAKE3 hashes"
        );
        assert_eq!(
            owned.digest(),
            borrowed.digest_hash().to_hex(),
            "CacheKey and CacheKeyRef must produce identical hex digests"
        );
        assert_eq!(
            owned.as_ref_key(),
            borrowed,
            "as_ref_key must match manually constructed CacheKeyRef"
        );
    }

    #[test]
    fn normalize_text_handles_tabs_spaces_cr_sequences_and_unicode_whitespace() {
        let base = CacheKeyRef::new("google2", "en", "zh-CN", "standard", "a\n\nb").digest_hash();
        for equivalent in [
            "  a\r\n\r\nb  ",
            "\ta\r\rb\t",
            "\r\na\n\rb\r\n",
            "\u{00A0}\u{3000}a\r\n\rb\u{3000}\u{00A0}",
        ] {
            let h =
                CacheKeyRef::new("google2", "en", "zh-CN", "standard", equivalent).digest_hash();
            assert_eq!(
                h, base,
                "equivalent text {equivalent:?} must normalize to same digest"
            );
        }

        // Internal tabs, multiple spaces, and blank-line counts remain distinct.
        let single_space =
            CacheKeyRef::new("google2", "en", "zh-CN", "standard", "a b").digest_hash();
        let multi_space =
            CacheKeyRef::new("google2", "en", "zh-CN", "standard", "a  b").digest_hash();
        let internal_tab =
            CacheKeyRef::new("google2", "en", "zh-CN", "standard", "a\tb").digest_hash();
        let single_nl =
            CacheKeyRef::new("google2", "en", "zh-CN", "standard", "a\nb").digest_hash();
        assert_ne!(single_space, multi_space, "multi-space stays distinct");
        assert_ne!(single_space, internal_tab, "internal tab stays distinct");
        assert_ne!(base, single_nl, "double newline vs single newline distinct");

        // All whitespace-only inputs collapse to the empty string digest.
        let empty = CacheKeyRef::new("google2", "en", "zh-CN", "standard", "").digest_hash();
        for blank in [" ", "\t", "\r", "\n", "\r\n", "  \t\r\n \u{3000} "] {
            let h = CacheKeyRef::new("google2", "en", "zh-CN", "standard", blank).digest_hash();
            assert_eq!(h, empty, "whitespace-only {blank:?} must match empty text");
        }
    }

    #[test]
    fn digest_handles_unicode_cjk_emoji_and_huge_inputs() {
        let all_empty = CacheKeyRef::new("", "", "", "", "").digest_hash();
        assert_eq!(
            all_empty.to_hex().len(),
            64,
            "all-empty key still yields 64-hex BLAKE3 digest"
        );

        let cjk = CacheKeyRef::new("google2", "zh-CN", "ja", "standard", "翻译缓存测试🚀👨‍👩‍👧‍👦")
            .digest_hash();
        let cjk_padded = CacheKeyRef::new(
            "google2",
            "zh-CN",
            "ja",
            "standard",
            "\n  翻译缓存测试🚀👨‍👩‍👧‍👦 \r\n",
        )
        .digest_hash();
        assert_eq!(cjk, cjk_padded, "CJK/emoji text trims cleanly");

        // NFC vs NFD codepoint sequences are distinct (no Unicode decomposition).
        let nfc = CacheKeyRef::new("google2", "fr", "en", "standard", "caf\u{00E9}").digest_hash();
        let nfd = CacheKeyRef::new("google2", "fr", "en", "standard", "cafe\u{0301}").digest_hash();
        assert_ne!(nfc, nfd, "NFC and NFD sequences produce distinct hashes");

        // Huge inputs (>256 KiB) with LF vs CRLF normalize identically and remain tail-sensitive.
        let chunk_lf = "hello 世界 🚀 line\n";
        let chunk_crlf = "hello 世界 🚀 line\r\n";
        let mut huge_lf = chunk_lf.repeat(12_000);
        let mut huge_crlf = format!("  {}", chunk_crlf.repeat(12_000));
        huge_lf.push_str("end");
        huge_crlf.push_str("end  \r\n");
        let h_lf = CacheKeyRef::new("google2", "en", "zh-CN", "standard", &huge_lf).digest_hash();
        let h_crlf =
            CacheKeyRef::new("google2", "en", "zh-CN", "standard", &huge_crlf).digest_hash();
        assert_eq!(h_lf, h_crlf, "huge LF and CRLF inputs must match");

        huge_lf.push('!');
        let h_mutated =
            CacheKeyRef::new("google2", "en", "zh-CN", "standard", &huge_lf).digest_hash();
        assert_ne!(
            h_lf, h_mutated,
            "single trailing byte change in huge input must alter digest"
        );
    }

    #[test]
    fn normalize_lang_handles_bcp47_subtags_non_ascii_and_over_64_byte_buffers() {
        for (input, expected) in [
            ("", ""),
            ("  \t\n ", ""),
            ("EN", "en"),
            ("ABCD", "abcd"),
            ("  zh_cn  ", "zh-CN"),
            ("zh-HANS-cn", "zh-Hans-CN"),
            ("sr_CYRL_rs", "sr-Cyrl-RS"),
            ("es-419", "es-419"),
            ("zh-CMN-hans-cn", "zh-cmn-Hans-CN"),
            ("en-US-X-CUSTOM", "en-US-x-custom"),
            ("sl-ROZAJ", "sl-rozaj"),
            ("en--us", "en--US"),
            ("zh-中文-cn", "zh-中文-CN"),
        ] {
            assert_eq!(
                normalize_lang(input),
                expected,
                "normalize_lang({input:?}) mismatch"
            );
        }

        // Exercise the 64-byte stack buffer flush boundaries (63, 64, 65, 128, 129 bytes).
        for total_len in [63_usize, 64, 65, 128, 129] {
            let suffix_len = total_len - 3; // "en-" prefix + suffix
            let long_upper = format!("EN_{}", "a".repeat(suffix_len));
            let long_canon = format!("en-{}", "a".repeat(suffix_len));
            assert_eq!(long_upper.len(), total_len, "test tag exact byte length");
            assert_eq!(
                normalize_lang(&long_upper),
                long_canon,
                "buffer boundary length {total_len} must normalize accurately"
            );
            let h1 = CacheKeyRef::new("p", &long_upper, "zh-CN", "m", "hi").digest_hash();
            let h2 = CacheKeyRef::new("p", &long_canon, "zh-CN", "m", "hi").digest_hash();
            assert_eq!(
                h1, h2,
                "streaming lang hash at length {total_len} must match canonical"
            );
        }
    }

    #[test]
    fn every_key_field_independently_isolates_digest_and_builder_order() {
        let base = CacheKeyRef::new("google2", "en", "zh-CN", "standard", "hello")
            .with_provider_fingerprint("fp-a")
            .with_glossary_hash("gh-a");
        let base_hash = base.digest_hash();

        let variants = [
            ("provider_id", {
                let mut k = base;
                k.provider_id = "bing";
                k
            }),
            ("provider_id case", {
                let mut k = base;
                k.provider_id = "Google2";
                k
            }),
            (
                "provider_fingerprint",
                base.with_provider_fingerprint("fp-b"),
            ),
            (
                "provider_fingerprint padded",
                base.with_provider_fingerprint(" fp-a "),
            ),
            ("source_lang", {
                let mut k = base;
                k.source_lang = "fr";
                k
            }),
            ("target_lang", {
                let mut k = base;
                k.target_lang = "ja";
                k
            }),
            ("mode", {
                let mut k = base;
                k.mode = "hover";
                k
            }),
            ("glossary_hash", base.with_glossary_hash("gh-b")),
            ("text", {
                let mut k = base;
                k.text = "world";
                k
            }),
        ];

        for (label, key) in variants {
            assert_ne!(
                key.digest_hash(),
                base_hash,
                "changing {label} must change BLAKE3 digest"
            );
        }

        // Builder order invariance and override semantics.
        let reversed_order = CacheKeyRef::new("google2", "en", "zh-CN", "standard", "hello")
            .with_glossary_hash("gh-a")
            .with_provider_fingerprint("fp-a");
        assert_eq!(
            reversed_order.digest_hash(),
            base_hash,
            "builder method order must not affect digest"
        );

        let overridden = base
            .with_provider_fingerprint("fp-tmp")
            .with_provider_fingerprint("fp-a")
            .with_glossary_hash("gh-tmp")
            .with_glossary_hash("gh-a");
        assert_eq!(
            overridden.digest_hash(),
            base_hash,
            "re-applying builder overwrites prior value"
        );
    }
}
