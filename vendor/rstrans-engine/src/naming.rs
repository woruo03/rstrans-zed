//! Variable-name candidate generation from translated English phrases.

use std::borrow::Cow;
use std::collections::HashSet;

use rstrans_protocol::config::NamingStyle;
use rstrans_protocol::types::VarNameCandidate;

const STOP_WORDS: &[&str] = &[
    "a", "an", "the", "of", "for", "to", "in", "on", "at", "by", "with", "from", "as", "is", "are",
    "was", "were", "be", "been", "being", "and", "or", "that", "this", "it", "its", "into", "onto",
    "upon", "about", "over", "under", "between", "through", "during", "before", "after", "above",
    "below", "up", "down", "out", "off",
];

/// Split a phrase into clean lowercase alphanumeric word tokens.
///
/// Handles spaces, punctuation, `snake_case`, `kebab-case`, `camelCase`, `PascalCase`,
/// and acronym boundaries like `HTTPServer` -> `["http", "server"]`.
fn tokenize_words(phrase: &str) -> Vec<String> {
    let mut raw_tokens = Vec::new();
    let mut current = String::new();

    for ch in phrase.chars() {
        if ch.is_alphanumeric() {
            current.push(ch);
        } else if !current.is_empty() {
            raw_tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        raw_tokens.push(current);
    }

    let mut words = Vec::new();
    for token in raw_tokens {
        split_camel_token(&token, &mut words);
    }
    words
}

fn split_camel_token(token: &str, out: &mut Vec<String>) {
    let chars: Vec<char> = token.chars().collect();
    if chars.is_empty() {
        return;
    }

    let mut start = 0;
    for i in 1..chars.len() {
        let prev = chars[i - 1];
        let curr = chars[i];
        let next = chars.get(i + 1).copied();

        let lower_to_upper = prev.is_ascii_lowercase() && curr.is_ascii_uppercase();
        let acronym_end = prev.is_ascii_uppercase()
            && curr.is_ascii_uppercase()
            && next.is_some_and(|n| n.is_ascii_lowercase());
        let alpha_digit_boundary = prev.is_ascii_alphabetic() && curr.is_ascii_digit()
            || prev.is_ascii_digit() && curr.is_ascii_alphabetic();

        if lower_to_upper || acronym_end || alpha_digit_boundary {
            let word: String = chars[start..i].iter().collect();
            out.push(word.to_ascii_lowercase());
            start = i;
        }
    }

    let tail: String = chars[start..].iter().collect();
    out.push(tail.to_ascii_lowercase());
}

fn strip_stop_words(mut words: Vec<String>) -> Vec<String> {
    if words.iter().all(|w| STOP_WORDS.contains(&w.as_str())) {
        return words;
    }
    words.retain(|w| !STOP_WORDS.contains(&w.as_str()));
    words
}

fn capitalize_into(out: &mut String, word: &str) {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return;
    };
    for ch in first.to_uppercase() {
        out.push(ch);
    }
    out.push_str(chars.as_str());
}

/// Format lowercase `words` according to `style`.
pub fn format_words<S: AsRef<str>>(words: &[S], style: NamingStyle) -> String {
    if words.is_empty() {
        return String::new();
    }

    let total_len: usize = words.iter().map(|w| w.as_ref().len()).sum();
    match style {
        NamingStyle::CamelCase => {
            let mut out = String::with_capacity(total_len);
            for (idx, word) in words.iter().enumerate() {
                let w = word.as_ref();
                if idx == 0 {
                    out.push_str(w);
                } else {
                    capitalize_into(&mut out, w);
                }
            }
            out
        }
        NamingStyle::PascalCase => {
            let mut out = String::with_capacity(total_len);
            for word in words {
                capitalize_into(&mut out, word.as_ref());
            }
            out
        }
        NamingStyle::SnakeCase => join_words(words, '_', total_len),
        NamingStyle::ScreamingSnakeCase => {
            let mut out = String::with_capacity(total_len + words.len().saturating_sub(1));
            for (idx, word) in words.iter().enumerate() {
                if idx > 0 {
                    out.push('_');
                }
                for ch in word.as_ref().chars() {
                    for uc in ch.to_uppercase() {
                        out.push(uc);
                    }
                }
            }
            out
        }
        NamingStyle::KebabCase => join_words(words, '-', total_len),
    }
}

fn join_words<S: AsRef<str>>(words: &[S], sep: char, total_len: usize) -> String {
    let mut out = String::with_capacity(total_len + words.len().saturating_sub(1));
    for (idx, word) in words.iter().enumerate() {
        if idx > 0 {
            out.push(sep);
        }
        out.push_str(word.as_ref());
    }
    out
}

/// Generate deduplicated [`VarNameCandidate`]s from an English `phrase` for `styles`.
///
/// Strips English articles, prepositions, stop-words, and non-alphanumeric characters
/// (falling back to keeping all extracted words if every word was a stop-word).
pub fn generate_candidates(phrase: &str, styles: &[NamingStyle]) -> Vec<VarNameCandidate> {
    let words = strip_stop_words(tokenize_words(phrase));
    if words.is_empty() {
        return Vec::new();
    }

    let requested: Cow<'_, [NamingStyle]> = if styles.is_empty() {
        Cow::Owned(NamingStyle::default_styles())
    } else {
        Cow::Borrowed(styles)
    };

    let mut seen = HashSet::new();
    let mut candidates = Vec::with_capacity(requested.len());
    for &style in requested.as_ref() {
        let name = format_words(&words, style);
        if !name.is_empty() && seen.insert(name.clone()) {
            candidates.push(VarNameCandidate { style, name });
        }
    }
    candidates
}

#[cfg(test)]
mod tests {
    use super::{format_words, generate_candidates};
    use rstrans_protocol::config::NamingStyle;

    #[test]
    fn format_words_covers_all_styles_and_empty() {
        let empty: [&str; 0] = [];
        assert_eq!(
            format_words(&empty, NamingStyle::CamelCase),
            "",
            "empty words yield empty string"
        );

        let words = ["get", "http", "server", "2"];
        assert_eq!(
            format_words(&words, NamingStyle::CamelCase),
            "getHttpServer2",
            "camelCase formatting"
        );
        assert_eq!(
            format_words(&words, NamingStyle::PascalCase),
            "GetHttpServer2",
            "PascalCase formatting"
        );
        assert_eq!(
            format_words(&words, NamingStyle::SnakeCase),
            "get_http_server_2",
            "snake_case formatting"
        );
        assert_eq!(
            format_words(&words, NamingStyle::ScreamingSnakeCase),
            "GET_HTTP_SERVER_2",
            "SCREAMING_SNAKE_CASE formatting"
        );
        assert_eq!(
            format_words(&words, NamingStyle::KebabCase),
            "get-http-server-2",
            "kebab-case formatting"
        );
    }

    #[test]
    fn splits_acronyms_camel_and_digit_boundaries() {
        let cands = generate_candidates("parseJSON2XML HTTPServer", &[NamingStyle::SnakeCase]);
        assert_eq!(cands.len(), 1, "expected 1 candidate");
        assert_eq!(
            cands[0].name, "parse_json_2_xml_http_server",
            "acronym and digit boundaries should split cleanly"
        );
    }

    #[test]
    fn keeps_words_when_all_are_stop_words_and_deduplicates_single_word() {
        let stop_only = generate_candidates("to be or in", &[NamingStyle::SnakeCase]);
        assert_eq!(stop_only.len(), 1, "expected 1 stop-word candidate");
        assert_eq!(
            stop_only[0].name, "to_be_or_in",
            "all-stop-word phrase should preserve words"
        );

        let single = generate_candidates(
            "cache",
            &[
                NamingStyle::CamelCase,
                NamingStyle::SnakeCase,
                NamingStyle::KebabCase,
                NamingStyle::PascalCase,
            ],
        );
        // camelCase, snake_case, and kebab-case all produce "cache" -> deduplicated.
        assert_eq!(
            single.len(),
            2,
            "identical formatted candidates deduplicate"
        );
        assert_eq!(single[0].name, "cache", "first deduplicated candidate");
        assert_eq!(single[1].name, "Cache", "second deduplicated candidate");
    }

    #[test]
    fn empty_or_punctuation_only_returns_no_candidates() {
        assert_eq!(
            generate_candidates("", &[]).len(),
            0,
            "empty input should yield no candidates"
        );
        assert_eq!(
            generate_candidates("   ---!!!...  ", &[]).len(),
            0,
            "punctuation-only input should yield no candidates"
        );
    }
}
