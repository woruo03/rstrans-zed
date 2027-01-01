//! Built-in CS/tech terminology preset merged with user `GlossaryConfig`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use regex::Regex;
use rstrans_protocol::config::GlossaryConfig;

use crate::store::update_len_prefixed;

/// Default technical terms preserved verbatim when `use_builtin_tech_terms` is enabled.
const BUILTIN_TECH_DNT: &[&str] = &[
    "borrow checker",
    "VS Code",
    "Node.js",
    "TypeScript",
    "JavaScript",
    "Kubernetes",
    "GraphQL",
    "Webview",
    "SQLite",
    "GitHub",
    "Docker",
    "Python",
    "tokio",
    "serde",
    "reqwest",
    "rayon",
    "rustc",
    "cargo",
    "clippy",
    "crate",
    "trait",
    "lifetime",
    "async",
    "await",
    "mutex",
    "HTTPS",
    "OAuth",
    "POSIX",
    "Regex",
    "Clang",
    "LLVM",
    "SIMD",
    "UTF-16",
    "UTF-8",
    "HTTP",
    "HTML",
    "JSON",
    "YAML",
    "TOML",
    "gRPC",
    "REST",
    "UUID",
    "wasm",
    "Rust",
    "CSS",
    "DOM",
    "SQL",
    "LRU",
    "JWT",
    "SDK",
    "IDE",
    "API",
    "CLI",
    "RPC",
    "LSP",
    "AST",
    "URL",
    "URI",
    "TCP",
    "UDP",
    "TLS",
    "SSH",
    "DNS",
    "EOF",
    "NaN",
    "CPU",
    "GPU",
    "RAM",
    "GCC",
    "XML",
    "Git",
    "PR",
    "CI",
    "CD",
];

struct GlossaryInner {
    enabled: bool,
    do_not_translate: Vec<String>,
    dnt_lower: Vec<String>,
    terms: Vec<(String, String)>,
    terms_lower_keys: Vec<String>,
    terms_lower: HashMap<String, usize>,
    terms_regex: Option<Regex>,
    dnt_regex: Option<Regex>,
    hash: String,
}

impl PartialEq for GlossaryInner {
    fn eq(&self, other: &Self) -> bool {
        self.enabled == other.enabled
            && self.hash == other.hash
            && self.do_not_translate == other.do_not_translate
            && self.terms == other.terms
    }
}

impl Eq for GlossaryInner {}

impl fmt::Debug for GlossaryInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GlossaryInner")
            .field("enabled", &self.enabled)
            .field("do_not_translate", &self.do_not_translate)
            .field("terms", &self.terms)
            .field("hash", &self.hash)
            .finish_non_exhaustive()
    }
}

/// Compiled, cheaply cloneable glossary used for placeholder protection and LLM prompt injection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glossary {
    inner: Arc<GlossaryInner>,
}

impl Glossary {
    /// Build a compiled [`Glossary`] from runtime [`GlossaryConfig`].
    pub fn from_config(config: &GlossaryConfig) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(if config.enabled { b"1" } else { b"0" });

        if !config.enabled {
            return Self {
                inner: Arc::new(GlossaryInner {
                    enabled: false,
                    do_not_translate: Vec::new(),
                    dnt_lower: Vec::new(),
                    terms: Vec::new(),
                    terms_lower_keys: Vec::new(),
                    terms_lower: HashMap::new(),
                    terms_regex: None,
                    dnt_regex: None,
                    hash: hasher.finalize().to_hex().to_string(),
                }),
            };
        }

        hasher.update(if config.use_builtin_tech_terms {
            b"1"
        } else {
            b"0"
        });

        let mut dnt_set = BTreeSet::new();
        if config.use_builtin_tech_terms {
            for term in BUILTIN_TECH_DNT {
                dnt_set.insert((*term).to_owned());
            }
        }
        for term in &config.do_not_translate {
            let trimmed = term.trim();
            if !trimmed.is_empty() {
                dnt_set.insert(trimmed.to_owned());
            }
        }

        let mut terms: Vec<(String, String)> = config
            .terms
            .iter()
            .filter_map(|(k, v)| {
                let key = k.trim();
                let val = v.trim();
                if key.is_empty() || val.is_empty() {
                    None
                } else {
                    Some((key.to_owned(), val.to_owned()))
                }
            })
            .collect();

        // Sort longest-first so multi-word terms win over shorter substrings.
        let mut do_not_translate: Vec<String> = dnt_set.into_iter().collect();
        do_not_translate.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        let mut seen_dnt_lower = HashSet::with_capacity(do_not_translate.len());
        do_not_translate.retain(|term| seen_dnt_lower.insert(term.to_lowercase()));

        terms.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        let mut seen_terms_lower = HashSet::with_capacity(terms.len());
        terms.retain(|(src, _)| seen_terms_lower.insert(src.to_lowercase()));

        // Length-prefix entries so characters like '=' or control bytes can never collide.
        update_len_prefixed(&mut hasher, b"dnt");
        let dnt_count = u64::try_from(do_not_translate.len()).unwrap_or(u64::MAX);
        hasher.update(&dnt_count.to_le_bytes());
        for term in &do_not_translate {
            update_len_prefixed(&mut hasher, term.as_bytes());
        }
        update_len_prefixed(&mut hasher, b"terms");
        let terms_count = u64::try_from(terms.len()).unwrap_or(u64::MAX);
        hasher.update(&terms_count.to_le_bytes());
        for (src, dst) in &terms {
            update_len_prefixed(&mut hasher, src.as_bytes());
            update_len_prefixed(&mut hasher, dst.as_bytes());
        }

        let dnt_lower: Vec<String> = do_not_translate.iter().map(|t| t.to_lowercase()).collect();
        let mut terms_lower_keys = Vec::with_capacity(terms.len());
        let mut terms_lower = HashMap::with_capacity(terms.len());
        for (idx, (src, _)) in terms.iter().enumerate() {
            let lower = src.to_lowercase();
            terms_lower.insert(lower.clone(), idx);
            terms_lower_keys.push(lower);
        }
        let terms_regex = build_alternation_regex(terms.iter().map(|(src, _)| src.as_str()));
        let dnt_regex = build_alternation_regex(do_not_translate.iter().map(String::as_str));

        Self {
            inner: Arc::new(GlossaryInner {
                enabled: true,
                do_not_translate,
                dnt_lower,
                terms,
                terms_lower_keys,
                terms_lower,
                terms_regex,
                dnt_regex,
                hash: hasher.finalize().to_hex().to_string(),
            }),
        }
    }

    /// Return whether glossary protection is enabled.
    pub fn is_enabled(&self) -> bool {
        self.inner.enabled
    }

    /// Return a stable BLAKE3 hash summarizing the active glossary for cache keys.
    pub fn hash(&self) -> &str {
        &self.inner.hash
    }

    /// Return deduplicated do-not-translate terms ordered longest-first.
    pub fn do_not_translate(&self) -> &[String] {
        &self.inner.do_not_translate
    }

    /// Return explicit `(source, target)` term overrides ordered longest-first.
    pub fn terms(&self) -> &[(String, String)] {
        &self.inner.terms
    }

    /// Return precompiled alternation regex matching explicit glossary terms, if available.
    pub(crate) fn terms_regex(&self) -> Option<&Regex> {
        self.inner.terms_regex.as_ref()
    }

    /// Return precompiled alternation regex matching do-not-translate terms, if available.
    pub(crate) fn dnt_regex(&self) -> Option<&Regex> {
        self.inner.dnt_regex.as_ref()
    }

    /// Look up the target override for a matched term string (Unicode case-insensitive).
    pub(crate) fn lookup_term_override(&self, matched: &str) -> Option<&str> {
        if matched
            .bytes()
            .all(|b| b.is_ascii() && !b.is_ascii_uppercase())
        {
            return self
                .inner
                .terms_lower
                .get(matched)
                .and_then(|&idx| self.inner.terms.get(idx))
                .map(|(_, dst)| dst.as_str());
        }
        let lower = matched.to_lowercase();
        self.inner
            .terms_lower
            .get(&lower)
            .and_then(|&idx| self.inner.terms.get(idx))
            .map(|(_, dst)| dst.as_str())
    }

    /// Return explicit glossary terms appearing in `text` (case-insensitive boundary check).
    pub fn match_terms(&self, text: &str) -> Vec<(&str, &str)> {
        if !self.inner.enabled {
            return Vec::new();
        }
        collect_matching(
            &self.inner.terms,
            &self.inner.terms_lower_keys,
            self.inner.terms_regex.as_ref(),
            text,
            |(src, _)| src.as_str(),
            |(src, dst)| (src.as_str(), dst.as_str()),
        )
    }

    /// Return do-not-translate terms appearing in `text` (case-insensitive boundary check).
    pub fn match_dnt(&self, text: &str) -> Vec<&str> {
        if !self.inner.enabled {
            return Vec::new();
        }
        collect_matching(
            &self.inner.do_not_translate,
            &self.inner.dnt_lower,
            self.inner.dnt_regex.as_ref(),
            text,
            String::as_str,
            String::as_str,
        )
    }

    /// Build a concise glossary instruction block for LLM system prompts matching `texts`.
    pub fn format_prompt_fragment(&self, texts: &[&str]) -> Option<String> {
        if !self.inner.enabled {
            return None;
        }

        let mut matched_terms = BTreeSet::new();
        let mut matched_term_keys_lower = HashSet::new();
        let mut matched_dnt = BTreeSet::new();
        for text in texts {
            for (src, dst) in self.match_terms(text) {
                matched_term_keys_lower.insert(src.to_lowercase());
                matched_terms.insert((src, dst));
            }
            for term in self.match_dnt(text) {
                matched_dnt.insert(term);
            }
        }
        matched_dnt.retain(|term| !matched_term_keys_lower.contains(&term.to_lowercase()));

        if matched_terms.is_empty() && matched_dnt.is_empty() {
            return None;
        }

        let mut lines = Vec::with_capacity(matched_terms.len() + 2);
        if !matched_terms.is_empty() {
            lines.push("Mandatory glossary translations:".to_owned());
            for (src, dst) in matched_terms {
                let s = sanitize_prompt_value(src);
                let d = sanitize_prompt_value(dst);
                lines.push(format!("- \"{s}\" -> \"{d}\""));
            }
        }
        if !matched_dnt.is_empty() {
            let mut dnt_line =
                String::from("Keep these technical terms verbatim (do not translate): ");
            for (idx, term) in matched_dnt.into_iter().enumerate() {
                if idx > 0 {
                    dnt_line.push_str(", ");
                }
                dnt_line.push_str(&sanitize_prompt_value(term));
            }
            dnt_line.push('.');
            lines.push(dnt_line);
        }

        Some(lines.join("\n"))
    }
}

fn collect_matching<'a, T, R>(
    items: &'a [T],
    lower_keys: &[String],
    regex: Option<&Regex>,
    text: &str,
    key_of: impl Fn(&'a T) -> &'a str,
    map_item: impl Fn(&'a T) -> R,
) -> Vec<R> {
    if let Some(re) = regex {
        let matched: HashSet<String> = re
            .find_iter(text)
            .map(|mat| mat.as_str().to_lowercase())
            .collect();
        if matched.is_empty() {
            return Vec::new();
        }
        return items
            .iter()
            .zip(lower_keys.iter())
            .filter(|(_, lower)| matched.contains(lower.as_str()))
            .map(|(item, _)| map_item(item))
            .collect();
    }
    items
        .iter()
        .filter(|item| contains_term(text, key_of(item)))
        .map(map_item)
        .collect()
}

fn sanitize_prompt_value(raw: &str) -> String {
    raw.chars()
        .map(|ch| match ch {
            '\r' | '\n' | '\t' => ' ',
            '"' => '\'',
            other if other.is_control() => ' ',
            other => other,
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Check whether `term` occurs in `haystack` with word-boundary semantics.
pub(crate) fn contains_term(haystack: &str, term: &str) -> bool {
    find_term_span(haystack, term, 0).is_some()
}

#[derive(Clone, Copy)]
struct AsciiEdgeChecks {
    left: bool,
    right: bool,
}

impl AsciiEdgeChecks {
    fn for_term(term: &str) -> Self {
        let bytes = term.as_bytes();
        Self {
            left: bytes.first().is_some_and(|&b| is_word_byte(b)),
            right: bytes.last().is_some_and(|&b| is_word_byte(b)),
        }
    }

    fn matches(self, haystack: &str, start: usize, end: usize) -> bool {
        let left_ok = !self.left
            || haystack[..start]
                .chars()
                .next_back()
                .is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_');
        let right_ok = !self.right
            || haystack[end..]
                .chars()
                .next()
                .is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_');
        left_ok && right_ok
    }
}

/// Find the first byte range `(start, end)` of `term` in `haystack[from..]`,
/// matching case-insensitively (both ASCII and Unicode) and honoring word boundaries.
pub(crate) fn find_term_span(haystack: &str, term: &str, from: usize) -> Option<(usize, usize)> {
    if term.is_empty() || from >= haystack.len() {
        return None;
    }

    let hay_slice = haystack.get(from..)?;
    let edges = AsciiEdgeChecks::for_term(term);

    if term.is_ascii() {
        let term_bytes = term.as_bytes();
        let hay_bytes = hay_slice.as_bytes();
        if term_bytes.len() > hay_bytes.len() {
            return None;
        }

        let mut idx = 0;
        while idx + term_bytes.len() <= hay_bytes.len() {
            let window = &hay_bytes[idx..idx + term_bytes.len()];
            if window.eq_ignore_ascii_case(term_bytes) {
                let abs_start = from + idx;
                let abs_end = abs_start + term_bytes.len();
                if edges.matches(haystack, abs_start, abs_end) {
                    return Some((abs_start, abs_end));
                }
            }
            idx += 1;
        }
        None
    } else {
        // Unicode case-insensitive match preserving exact byte offsets and ASCII edge boundaries.
        find_unicode_case_insensitive(haystack, from, term, edges)
    }
}

fn find_unicode_case_insensitive(
    haystack: &str,
    from: usize,
    needle: &str,
    edges: AsciiEdgeChecks,
) -> Option<(usize, usize)> {
    let needle_lower: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    if needle_lower.is_empty() {
        return None;
    }

    let hay_slice = haystack.get(from..)?;
    for (rel_start, _) in hay_slice.char_indices() {
        let mut hay_chars = hay_slice[rel_start..].char_indices();
        let mut matched_len = 0usize;
        let mut needle_pos = 0usize;
        let mut matched_ok = true;

        while needle_pos < needle_lower.len() {
            let Some((rel_byte, ch)) = hay_chars.next() else {
                matched_ok = false;
                break;
            };
            let mut char_ok = true;
            for lc in ch.to_lowercase() {
                if needle_lower.get(needle_pos) == Some(&lc) {
                    needle_pos += 1;
                } else {
                    char_ok = false;
                    break;
                }
            }
            if !char_ok {
                matched_ok = false;
                break;
            }
            matched_len = rel_byte + ch.len_utf8();
        }

        if matched_ok && needle_pos == needle_lower.len() {
            let abs_start = from + rel_start;
            let abs_end = abs_start + matched_len;
            if edges.matches(haystack, abs_start, abs_end) {
                return Some((abs_start, abs_end));
            }
        }
    }
    None
}

fn build_alternation_regex<'a>(entries: impl IntoIterator<Item = &'a str>) -> Option<Regex> {
    let mut pattern = String::from("(?i)");
    let mut count = 0usize;
    for entry in entries {
        if entry.is_empty() {
            continue;
        }
        if count > 0 {
            pattern.push('|');
        }
        let bytes = entry.as_bytes();
        if is_word_byte(bytes[0]) {
            pattern.push_str(r"(?-u:\b)");
        }
        pattern.push_str(&regex::escape(entry));
        if is_word_byte(bytes[bytes.len() - 1]) {
            pattern.push_str(r"(?-u:\b)");
        }
        count += 1;
    }
    if count == 0 {
        return None;
    }
    Regex::new(&pattern).ok()
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn sample_config() -> GlossaryConfig {
        let mut terms = BTreeMap::new();
        terms.insert("daemon".to_owned(), "守护进程".to_owned());
        terms.insert("daemon process".to_owned(), "后台守护进程".to_owned());
        terms.insert("  ".to_owned(), "ignored".to_owned());
        terms.insert("emptyVal".to_owned(), "   ".to_owned());

        GlossaryConfig {
            enabled: true,
            use_builtin_tech_terms: false,
            do_not_translate: vec![
                "RsTrans".to_owned(),
                "  RsTrans  ".to_owned(),
                "RPC".to_owned(),
                "   ".to_owned(),
            ],
            terms,
        }
    }

    #[test]
    fn disabled_glossary_returns_no_matches_and_no_prompt_fragment() {
        let mut cfg = sample_config();
        cfg.enabled = false;
        let glossary = Glossary::from_config(&cfg);

        assert!(!glossary.is_enabled(), "glossary should report disabled");
        assert!(
            glossary.match_terms("Start daemon process").is_empty(),
            "disabled glossary must not match terms"
        );
        assert!(
            glossary.match_dnt("RsTrans RPC").is_empty(),
            "disabled glossary must not match dnt"
        );
        assert!(
            glossary
                .format_prompt_fragment(&["RsTrans daemon"])
                .is_none(),
            "disabled glossary must produce no prompt fragment"
        );
    }

    #[test]
    fn orders_longest_first_deduplicates_and_enforces_word_boundaries() {
        let glossary = Glossary::from_config(&sample_config());

        assert_eq!(
            glossary.terms()[0].0,
            "daemon process",
            "longer multi-word term must sort before shorter prefix"
        );
        assert_eq!(
            glossary.do_not_translate(),
            &["RsTrans".to_owned(), "RPC".to_owned()],
            "dnt terms should be trimmed, deduplicated, and sorted longest-first"
        );

        assert_eq!(
            glossary.match_dnt("Use RsTrans over RPC"),
            vec!["RsTrans", "RPC"],
            "exact word-boundary dnt terms should match"
        );
        assert!(
            glossary.match_dnt("superRPCmode").is_empty(),
            "substrings inside larger identifiers must not match ASCII word boundary"
        );
        assert_eq!(
            glossary.lookup_term_override("DAEMON"),
            Some("守护进程"),
            "term override lookup should be case-insensitive"
        );
    }

    #[test]
    fn unicode_find_term_span_preserves_byte_offsets() {
        let text = "启动 Café 服务后检查";
        let span = find_term_span(text, "café", 0).expect("unicode term should match");
        assert_eq!(
            &text[span.0..span.1],
            "Café",
            "returned byte span must slice the original casing verbatim"
        );
    }

    #[test]
    fn format_prompt_fragment_sanitizes_control_chars_and_quotes() {
        let mut cfg = GlossaryConfig {
            enabled: true,
            use_builtin_tech_terms: false,
            do_not_translate: vec!["Bad\n\"Term\"".to_owned()],
            terms: BTreeMap::new(),
        };
        cfg.terms.insert("ctx".to_owned(), "上\t下\"文".to_owned());
        let glossary = Glossary::from_config(&cfg);

        let fragment = glossary
            .format_prompt_fragment(&["Check ctx and Bad\n\"Term\""])
            .expect("matched terms should emit prompt fragment");
        assert!(
            fragment.contains("- \"ctx\" -> \"上 下'文\""),
            "tabs and double quotes must be sanitized in term lines: {fragment}"
        );
        assert!(
            fragment.contains("Bad 'Term'"),
            "newlines and double quotes must be sanitized in dnt list: {fragment}"
        );
    }

    #[test]
    fn hash_changes_when_glossary_content_changes() {
        let g1 = Glossary::from_config(&sample_config());
        let mut cfg2 = sample_config();
        cfg2.do_not_translate.push("SQLite".to_owned());
        let g2 = Glossary::from_config(&cfg2);

        assert_ne!(
            g1.hash(),
            g2.hash(),
            "adding a dnt term must change the glossary cache hash"
        );
        assert_eq!(
            find_term_span("éİ", "éi", 0),
            None,
            "partial multi-char lowercase expansion must not return truncated prefix match"
        );
    }

    #[test]
    fn disabled_glossary_hash_and_eq_ignore_builtin_tech_terms_flag() {
        let mut cfg_on = sample_config();
        cfg_on.enabled = false;
        cfg_on.use_builtin_tech_terms = true;

        let mut cfg_off = sample_config();
        cfg_off.enabled = false;
        cfg_off.use_builtin_tech_terms = false;

        let g_on = Glossary::from_config(&cfg_on);
        let g_off = Glossary::from_config(&cfg_off);

        assert_eq!(
            g_on.hash(),
            g_off.hash(),
            "disabled glossary hash must not depend on use_builtin_tech_terms"
        );
        assert_eq!(
            g_on, g_off,
            "disabled glossaries differing only in use_builtin_tech_terms must compare equal"
        );
    }

    #[test]
    fn non_ascii_terms_enforce_ascii_word_boundaries_on_ascii_edges() {
        let mut terms = BTreeMap::new();
        terms.insert("Café".to_owned(), "咖啡馆".to_owned());
        terms.insert("über".to_owned(), "超级".to_owned());
        terms.insert("naïve".to_owned(), "朴素".to_owned());
        terms.insert("守护进程".to_owned(), "daemon".to_owned());

        let glossary = Glossary::from_config(&GlossaryConfig {
            enabled: true,
            use_builtin_tech_terms: false,
            do_not_translate: Vec::new(),
            terms,
        });

        assert_eq!(
            glossary.match_terms("McCafé übers unnaïve naïves"),
            Vec::<(&str, &str)>::new(),
            "accented terms with ASCII word edges must not match inside larger ASCII words"
        );
        assert_eq!(
            glossary.match_terms("Visit Café and über naïve!"),
            vec![("naïve", "朴素"), ("Café", "咖啡馆"), ("über", "超级")],
            "standalone accented terms must still match"
        );
        assert_eq!(
            glossary.match_terms("启动Café服务与守护进程测试"),
            vec![("守护进程", "daemon"), ("Café", "咖啡馆")],
            "CJK substring matching and CJK-adjacent accented terms must still match"
        );
    }

    #[test]
    fn builtin_tech_terms_toggle_affects_matching_and_hash() {
        let cfg_on = GlossaryConfig {
            enabled: true,
            use_builtin_tech_terms: true,
            do_not_translate: Vec::new(),
            terms: BTreeMap::new(),
        };
        let cfg_off = GlossaryConfig {
            enabled: true,
            use_builtin_tech_terms: false,
            do_not_translate: Vec::new(),
            terms: BTreeMap::new(),
        };
        let g_on = Glossary::from_config(&cfg_on);
        let g_off = Glossary::from_config(&cfg_off);

        assert_ne!(g_on.hash(), g_off.hash());
        assert_ne!(g_on, g_off);
        assert_eq!(g_off.do_not_translate(), Vec::<String>::new());
        assert!(g_off.dnt_regex().is_none());
        assert!(g_off.terms_regex().is_none());
        assert_eq!(
            g_on.match_dnt("Check Node.js, borrow checker, UTF-8 and Kubernetes"),
            vec!["borrow checker", "Kubernetes", "Node.js", "UTF-8"]
        );
        assert_eq!(
            g_off.match_dnt("Check Node.js, borrow checker, UTF-8 and Kubernetes"),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn special_regex_metacharacters_match_literally_not_as_patterns() {
        let mut terms = BTreeMap::new();
        terms.insert("foo.bar".to_owned(), "点分键".to_owned());
        terms.insert("[a-z]".to_owned(), "字符类".to_owned());
        terms.insert("$HOME".to_owned(), "主目录".to_owned());

        let g = Glossary::from_config(&GlossaryConfig {
            enabled: true,
            use_builtin_tech_terms: false,
            do_not_translate: vec![
                "C++".to_owned(),
                "a(b)*c?".to_owned(),
                "x|y".to_owned(),
                r"dir\sub".to_owned(),
            ],
            terms,
        });

        // Metacharacters must not act as wildcards/alternations/character classes.
        assert_eq!(
            g.match_terms("fooXbar matches x and HOME"),
            Vec::<(&str, &str)>::new()
        );
        assert_eq!(
            g.match_terms("Use foo.bar with [a-z] and $HOME"),
            vec![
                ("foo.bar", "点分键"),
                ("$HOME", "主目录"),
                ("[a-z]", "字符类"),
            ]
        );
        assert_eq!(g.match_dnt("C and ac and x and dirsub"), Vec::<&str>::new());
        assert_eq!(
            g.match_dnt(r"Prefer C++ with a(b)*c?, x|y, and dir\sub"),
            vec!["a(b)*c?", r"dir\sub", "C++", "x|y"]
        );
        // Word-char start 'C' in "C++" still enforces left boundary while '+' has no right boundary.
        assert_eq!(g.match_dnt("ObjectiveC++"), Vec::<&str>::new());
        assert_eq!(g.match_dnt("Modern C++20"), vec!["C++"]);
    }

    #[test]
    fn overlapping_substring_precedence_and_case_insensitive_dedup() {
        let mut terms = BTreeMap::new();
        terms.insert("cache".to_owned(), "缓存".to_owned());
        terms.insert("cache entry".to_owned(), "缓存项".to_owned());
        terms.insert("cache entry key".to_owned(), "缓存项键".to_owned());
        terms.insert("CACHE".to_owned(), "重复大小写".to_owned());

        let g = Glossary::from_config(&GlossaryConfig {
            enabled: true,
            use_builtin_tech_terms: false,
            do_not_translate: vec![
                "rpc".to_owned(),
                "RPC".to_owned(),
                "gRPC".to_owned(),
                "gRPC server".to_owned(),
            ],
            terms,
        });

        let term_keys: Vec<&str> = g.terms().iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            term_keys,
            vec!["cache entry key", "cache entry", "CACHE"],
            "terms sort longest-first, tie-break lexicographically, and deduplicate case-insensitively"
        );
        assert_eq!(
            g.do_not_translate(),
            &[
                "gRPC server".to_owned(),
                "gRPC".to_owned(),
                "RPC".to_owned(),
            ]
        );
    }

    #[test]
    fn empty_and_whitespace_entries_produce_identical_glossary_and_hash() {
        let mut noisy_terms = BTreeMap::new();
        noisy_terms.insert(String::new(), "v".to_owned());
        noisy_terms.insert("   \t\n ".to_owned(), "v".to_owned());
        noisy_terms.insert("k".to_owned(), "   ".to_owned());

        let g_noisy = Glossary::from_config(&GlossaryConfig {
            enabled: true,
            use_builtin_tech_terms: false,
            do_not_translate: vec![String::new(), "   ".to_owned(), "\t\r\n".to_owned()],
            terms: noisy_terms,
        });
        let g_clean = Glossary::from_config(&GlossaryConfig {
            enabled: true,
            use_builtin_tech_terms: false,
            do_not_translate: Vec::new(),
            terms: BTreeMap::new(),
        });

        assert_eq!(g_noisy, g_clean);
        assert_eq!(g_noisy.hash(), g_clean.hash());
        assert_eq!(g_noisy.format_prompt_fragment(&["anything"]), None);
        assert!(format!("{g_noisy:?}").contains("Glossary"));
    }

    #[test]
    fn lookup_term_override_handles_ascii_fast_path_and_unicode_slow_path() {
        let mut terms = BTreeMap::new();
        terms.insert("tokio".to_owned(), "异步运行时".to_owned());
        terms.insert("Café".to_owned(), "咖啡馆".to_owned());
        let g = Glossary::from_config(&GlossaryConfig {
            enabled: true,
            use_builtin_tech_terms: false,
            do_not_translate: Vec::new(),
            terms,
        });

        assert_eq!(g.lookup_term_override("tokio"), Some("异步运行时"));
        assert_eq!(g.lookup_term_override("TOKIO"), Some("异步运行时"));
        assert_eq!(g.lookup_term_override("CAFÉ"), Some("咖啡馆"));
        assert_eq!(g.lookup_term_override("café"), Some("咖啡馆"));
        assert_eq!(g.lookup_term_override("missing"), None);
    }

    #[test]
    fn find_term_span_and_collect_matching_fallback_edge_cases() {
        assert_eq!(find_term_span("hello", "", 0), None);
        assert_eq!(find_term_span("hello", "hello", 5), None);
        assert_eq!(find_term_span("hi", "hello", 0), None);

        // Non-zero `from` finds second occurrence while skipping embedded word.
        let text = "API myAPI API!";
        let first = find_term_span(text, "api", 0).expect("first API");
        assert_eq!(&text[first.0..first.1], "API");
        let second = find_term_span(text, "api", first.1).expect("second API");
        assert_eq!(second, (10, 13));
        assert_eq!(&text[second.0..second.1], "API");

        // Fallback path in collect_matching when regex is None.
        let items = vec!["Alpha".to_owned(), "Beta".to_owned()];
        let lowers = vec!["alpha".to_owned(), "beta".to_owned()];
        let found = collect_matching(
            &items,
            &lowers,
            None,
            "use alpha here",
            String::as_str,
            String::as_str,
        );
        assert_eq!(found, vec!["Alpha"]);
        assert!(contains_term("use alpha here", "ALPHA"));
        assert!(!contains_term("use alpha_beta here", "alpha"));
    }

    #[test]
    fn find_term_span_enforces_ascii_word_boundaries_for_unicode_terms() {
        assert_eq!(
            find_term_span("McCafé", "Café", 0),
            None,
            "left ASCII edge of Café must reject embedded McCafé"
        );
        assert_eq!(
            find_term_span("übers", "über", 0),
            None,
            "right ASCII edge of über must reject embedded übers"
        );
        assert_eq!(
            find_term_span("unnaïve naïves", "naïve", 0),
            None,
            "both ASCII edges of naïve must reject embedded words"
        );

        let mixed = "McCafé Café übers über";
        let cafe = find_term_span(mixed, "café", 0).expect("standalone Café after McCafé");
        assert_eq!(&mixed[cafe.0..cafe.1], "Café");
        assert_eq!(cafe.0, "McCafé ".len());

        let uber = find_term_span(mixed, "ÜBER", 0).expect("standalone über after übers");
        assert_eq!(&mixed[uber.0..uber.1], "über");

        // CJK neighbors are non-ASCII and must still match; non-zero `from` inside ASCII word must reject.
        let cjk = "启动Café服务";
        let cjk_span = find_term_span(cjk, "café", 0).expect("CJK-adjacent Café");
        assert_eq!(&cjk[cjk_span.0..cjk_span.1], "Café");
        assert_eq!(
            find_term_span("McCafé", "Café", 2),
            None,
            "non-zero `from` immediately after ASCII word char must still reject left edge"
        );
    }

    #[test]
    fn format_prompt_fragment_handles_terms_only_dnt_only_and_multi_text_union() {
        let mut terms = BTreeMap::new();
        terms.insert("socket".to_owned(), "套接字".to_owned());
        let g = Glossary::from_config(&GlossaryConfig {
            enabled: true,
            use_builtin_tech_terms: false,
            do_not_translate: vec!["QUIC".to_owned()],
            terms,
        });

        let terms_only = g
            .format_prompt_fragment(&["open socket"])
            .expect("terms-only fragment");
        assert!(terms_only.contains("Mandatory glossary translations:"));
        assert!(!terms_only.contains("Keep these technical terms"));

        let dnt_only = g
            .format_prompt_fragment(&["enable QUIC"])
            .expect("dnt-only fragment");
        assert!(!dnt_only.contains("Mandatory glossary translations:"));
        assert!(dnt_only.contains("QUIC."));

        let both = g
            .format_prompt_fragment(&["open socket", "over QUIC"])
            .expect("combined fragment");
        assert!(both.contains("\"socket\" -> \"套接字\""));
        assert!(both.contains("QUIC."));

        assert_eq!(g.format_prompt_fragment(&["plain sentence"]), None);
    }
}
