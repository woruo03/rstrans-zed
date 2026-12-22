//! Trivial string literal filtering and quote stripping.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

static URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:https?|ftp|wss?|mailto|file|data):\S+$").expect("valid"));

static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
        .expect("valid")
});

static HEX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:#|0x)[0-9a-f]+$|^[0-9a-f]{8,}$").expect("valid"));

static PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[A-Za-z]:\\|\.{1,2}[\\/]|~[\\/]|/)\S*$").expect("valid"));

static IDENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_.:/\-]*$").expect("valid"));

static TEMPLATE_INTERP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:\$\{[^}]+\}|\{\{[^}]+\}\}|[%#]\{[^}]+\})\s*$").expect("valid")
});

/// Strip outer string literal delimiters (quotes, backticks, triple quotes, and
/// language prefixes such as Rust `r#"..."#`, C++ `R"(...)"`, or Python `f"""..."""`).
pub fn strip_string_quotes(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "";
    }

    // C++ raw strings: R"delim(...)delim", u8R"(...)", LR"(...)", uR"(...)", UR"(...)"
    if let Some((_, _, content)) = parse_cpp_raw_string(trimmed) {
        return content;
    }

    // Rust raw strings: r"...", r#"..."#, br#"..."#, cr#"..."#
    if let Some((_, _, content)) = parse_rust_raw_string(trimmed) {
        return content;
    }

    // Python/Rust/C/Bash short literal prefixes before quotes (b, c, f, l, r, u, u8, $, rb, fr, etc.)
    let candidate = strip_literal_prefix(trimmed);

    for delim in ["\"\"\"", "'''", "\"", "'", "`"] {
        if candidate.len() >= delim.len() * 2
            && let Some(rest) = candidate.strip_prefix(delim)
            && let Some(inner) = rest.strip_suffix(delim)
        {
            return inner;
        }
    }

    trimmed
}

/// Format a translated string back into its original literal delimiter style using
/// `language_id` for language-specific raw string rules (such as Python raw strings and
/// Go backtick literals, where backslashes are never escaped).
///
/// If the delimiter style cannot be parsed safely, returns `raw_text` unchanged
/// instead of emitting bare unquoted text.
pub fn format_string_replacement_for_language(
    raw_text: &str,
    translated: &str,
    language_id: &str,
) -> String {
    let lead_len = raw_text.len().saturating_sub(raw_text.trim_start().len());
    let trail_len = raw_text.len().saturating_sub(raw_text.trim_end().len());
    let leading = &raw_text[..lead_len];
    let trailing = &raw_text[raw_text.len().saturating_sub(trail_len)..];
    let trimmed = raw_text.trim();

    let formatted = if !is_python_language(language_id)
        && let Some(cpp_raw) = format_cpp_raw_string(trimmed, translated)
    {
        cpp_raw
    } else if !is_python_language(language_id)
        && let Some(raw_replaced) = format_rust_raw_string(trimmed, translated)
    {
        raw_replaced
    } else if let Some(delim_replaced) = format_delimited_string(trimmed, translated, language_id) {
        delim_replaced
    } else {
        return raw_text.to_owned();
    };

    let mut out = String::with_capacity(leading.len() + formatted.len() + trailing.len());
    out.push_str(leading);
    out.push_str(&formatted);
    out.push_str(trailing);
    out
}

fn parse_cpp_raw_string(trimmed: &str) -> Option<(&str, &str, &str)> {
    let prefix_len = if trimmed.starts_with("u8R\"") {
        2
    } else if trimmed.starts_with("LR\"")
        || trimmed.starts_with("uR\"")
        || trimmed.starts_with("UR\"")
    {
        1
    } else if trimmed.starts_with("R\"") {
        0
    } else {
        return None;
    };
    let prefix_tag = &trimmed[..prefix_len];
    let after_open = &trimmed[prefix_len + 2..];
    let paren_idx = after_open.find('(')?;
    let delim = &after_open[..paren_idx];
    if delim.len() > 16
        || delim
            .bytes()
            .any(|b| b.is_ascii_whitespace() || matches!(b, b'(' | b')' | b'\\'))
    {
        return None;
    }
    let body_and_close = &after_open[paren_idx + 1..];
    let content = body_and_close
        .strip_suffix('"')?
        .strip_suffix(delim)?
        .strip_suffix(')')?;
    Some((prefix_tag, delim, content))
}

fn contains_cpp_close_delim(text: &str, delim: &str) -> bool {
    let bytes = text.as_bytes();
    let delim_bytes = delim.as_bytes();
    let mut start = 0_usize;
    while let Some(rel) = text[start..].find(')') {
        let after = start + rel + 1;
        if bytes.get(after..after + delim_bytes.len()) == Some(delim_bytes)
            && bytes.get(after + delim_bytes.len()) == Some(&b'"')
        {
            return true;
        }
        start = after;
    }
    false
}

fn format_cpp_raw_string(trimmed: &str, translated: &str) -> Option<String> {
    let (prefix_tag, orig_delim, _) = parse_cpp_raw_string(trimmed)?;
    let mut delim = Cow::Borrowed(orig_delim);
    if contains_cpp_close_delim(translated, &delim) {
        let mut idx = 0_u32;
        loop {
            let candidate = format!("rs{idx}");
            if !contains_cpp_close_delim(translated, &candidate) {
                delim = Cow::Owned(candidate);
                break;
            }
            idx = idx.saturating_add(1);
        }
    }
    Some(format!("{prefix_tag}R\"{delim}({translated}){delim}\""))
}

fn is_python_raw_triple_quote(after_hashes: &str) -> bool {
    after_hashes.len() >= 6
        && ((after_hashes.starts_with("\"\"\"") && after_hashes.ends_with("\"\"\""))
            || (after_hashes.starts_with("'''") && after_hashes.ends_with("'''")))
}

fn parse_rust_raw_string(trimmed: &str) -> Option<(&str, usize, &str)> {
    let (prefix_tag, rest) = if let Some(after) = trimmed.strip_prefix("br") {
        ("br", after)
    } else if let Some(after) = trimmed.strip_prefix("cr") {
        ("cr", after)
    } else {
        let after = trimmed.strip_prefix('r')?;
        ("r", after)
    };
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    let after_hashes = &rest[hashes..];
    // Leave Python raw triple-quoted strings (r"""...""" / br"""...""" / r'''...''') to triple-quote handling.
    if hashes == 0 && is_python_raw_triple_quote(after_hashes) {
        return None;
    }
    let inner = after_hashes.strip_prefix('"')?;
    let suffix = &rest[..hashes];
    let without_suffix = inner.strip_suffix(suffix)?;
    let content = without_suffix.strip_suffix('"')?;
    Some((prefix_tag, hashes, content))
}

fn format_rust_raw_string(trimmed: &str, translated: &str) -> Option<String> {
    let (prefix_tag, mut hashes, _) = parse_rust_raw_string(trimmed)?;
    let bytes = translated.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut run = 0usize;
            while i + 1 + run < bytes.len() && bytes[i + 1 + run] == b'#' {
                run += 1;
            }
            if run >= hashes {
                hashes = run + 1;
            }
            i += 1 + run;
        } else {
            i += 1;
        }
    }
    let fence = "#".repeat(hashes);
    Some(format!("{prefix_tag}{fence}\"{translated}\"{fence}"))
}

fn strip_matching_delim<'a>(candidate: &str, delims: &[&'a str]) -> Option<(&'a str, char)> {
    for &delim in delims {
        if candidate.len() >= delim.len() * 2
            && candidate.starts_with(delim)
            && candidate.ends_with(delim)
        {
            return Some((delim, delim.chars().next()?));
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RawFormatMode {
    NonRaw,
    RawVerbatim,
    RawFallbackToEscaped,
}

fn format_with_raw_fallback(
    prefix: &str,
    delim: &str,
    translated: &str,
    mode: RawFormatMode,
    escape: impl FnOnce() -> String,
) -> String {
    match mode {
        RawFormatMode::RawVerbatim => format!("{prefix}{delim}{translated}{delim}"),
        RawFormatMode::RawFallbackToEscaped => {
            let non_raw_prefix = drop_raw_prefix(prefix);
            format!("{non_raw_prefix}{delim}{}{delim}", escape())
        }
        RawFormatMode::NonRaw => format!("{prefix}{delim}{}{delim}", escape()),
    }
}

fn format_delimited_string(trimmed: &str, translated: &str, language_id: &str) -> Option<String> {
    let prefix_len = literal_prefix_len(trimmed);
    let prefix = &trimmed[..prefix_len];
    let candidate = &trimmed[prefix_len..];
    let is_raw = prefix.bytes().any(|b| matches!(b, b'r' | b'R'));

    if let Some((delim, quote)) = strip_matching_delim(candidate, &["\"\"\"", "'''"]) {
        let mode = if !is_raw {
            RawFormatMode::NonRaw
        } else if !translated.contains(delim)
            && !translated.ends_with(quote)
            && !has_odd_trailing_backslashes(translated)
        {
            RawFormatMode::RawVerbatim
        } else {
            RawFormatMode::RawFallbackToEscaped
        };
        return Some(format_with_raw_fallback(
            prefix,
            delim,
            translated,
            mode,
            || escape_triple_quoted(translated, delim, quote),
        ));
    }

    if let Some((delim, quote)) = strip_matching_delim(candidate, &["\"", "'", "`"]) {
        if quote == '`' && prefix.is_empty() && is_go_language(language_id) {
            if !translated.contains('`') {
                return Some(format!("`{translated}`"));
            }
            let escaped = escape_single_delimited(translated, '"', StringNewlineMode::Escape);
            return Some(format!("\"{escaped}\""));
        }
        let newline_mode = if quote == '`' {
            StringNewlineMode::Preserve
        } else {
            StringNewlineMode::Escape
        };
        let mode = if !is_raw {
            RawFormatMode::NonRaw
        } else if !translated.contains(quote)
            && (newline_mode == StringNewlineMode::Preserve
                || (!translated.contains('\n') && !translated.contains('\r')))
            && !has_odd_trailing_backslashes(translated)
        {
            RawFormatMode::RawVerbatim
        } else {
            RawFormatMode::RawFallbackToEscaped
        };
        return Some(format_with_raw_fallback(
            prefix,
            delim,
            translated,
            mode,
            || escape_single_delimited(translated, quote, newline_mode),
        ));
    }

    None
}

fn is_go_language(language_id: &str) -> bool {
    let trimmed = language_id.trim();
    trimmed.eq_ignore_ascii_case("go") || trimmed.eq_ignore_ascii_case("golang")
}

fn is_python_language(language_id: &str) -> bool {
    let trimmed = language_id.trim();
    trimmed.eq_ignore_ascii_case("python") || trimmed.eq_ignore_ascii_case("py")
}

fn has_odd_trailing_backslashes(s: &str) -> bool {
    s.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

fn drop_raw_prefix(prefix: &str) -> String {
    prefix.chars().filter(|&c| c != 'r' && c != 'R').collect()
}

fn escape_triple_quoted(text: &str, delim: &str, quote: char) -> String {
    let mut out = text.replace('\\', "\\\\");
    let escaped_delim = match delim {
        "\"\"\"" => "\\\"\\\"\\\"",
        "'''" => "\\'\\'\\'",
        _ => delim,
    };
    out = out.replace(delim, escaped_delim);
    if out.ends_with(quote) {
        let len = out.len();
        let before = &out[..len - quote.len_utf8()];
        let trailing_slashes = before.bytes().rev().take_while(|&b| b == b'\\').count();
        if trailing_slashes % 2 == 0 {
            out.insert(len - quote.len_utf8(), '\\');
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StringNewlineMode {
    Preserve,
    Escape,
}

fn escape_single_delimited(text: &str, quote: char, newline_mode: StringNewlineMode) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            '\n' if newline_mode == StringNewlineMode::Escape => out.push_str("\\n"),
            '\r' if newline_mode == StringNewlineMode::Escape => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out
}

fn literal_prefix_len(s: &str) -> usize {
    let bytes = s.as_bytes();
    let candidate_len = if bytes.len() >= 2
        && ((bytes[0] == b'u' || bytes[0] == b'U') && bytes[1] == b'8'
            || matches!(bytes[..2], [b'$', b'@'] | [b'@', b'$'])
            || matches!(
                bytes[..2],
                [
                    b'b' | b'B' | b'c' | b'C' | b'f' | b'F' | b'r' | b'R' | b'u' | b'U',
                    b'b' | b'B' | b'f' | b'F' | b'r' | b'R' | b'u' | b'U',
                ]
            )) {
        2
    } else {
        usize::from(bytes.first().is_some_and(|b| {
            matches!(
                b,
                b'b' | b'B'
                    | b'c'
                    | b'C'
                    | b'f'
                    | b'F'
                    | b'l'
                    | b'L'
                    | b'r'
                    | b'R'
                    | b'u'
                    | b'U'
                    | b'$'
                    | b'@'
            )
        }))
    };
    let after = &s[candidate_len..];
    if after.starts_with('"') || after.starts_with('\'') || after.starts_with('`') {
        candidate_len
    } else {
        0
    }
}

fn strip_literal_prefix(s: &str) -> &str {
    &s[literal_prefix_len(s)..]
}

/// Return `true` if a string literal (raw with outer quotes/prefixes) contains
/// natural-language text worth translating.
///
/// Rejects empty strings, ASCII strings with fewer than two alphabetic characters,
/// URLs, file paths, hex literals, UUIDs, pure numbers/symbols, and single
/// identifiers without spaces or CJK prose.
pub fn is_meaningful_string(text: &str) -> bool {
    is_meaningful_content(strip_string_quotes(text))
}

/// Return `true` if already-unquoted string literal content contains
/// natural-language text worth translating.
///
/// Unlike [`is_meaningful_string`], this does not strip outer quotes, avoiding
/// double-stripping when callers already hold `StringSpan::content`.
pub fn is_meaningful_content(content: &str) -> bool {
    let content = content.trim();
    if content.is_empty() {
        return false;
    }

    let mut alpha_or_cjk = 0_usize;
    let mut has_whitespace = false;
    let mut has_cjk = false;

    for ch in content.chars() {
        if ch.is_whitespace() {
            has_whitespace = true;
        }
        if is_cjk(ch) {
            has_cjk = true;
            alpha_or_cjk += 1;
        } else if ch.is_alphabetic() {
            alpha_or_cjk += 1;
        }
    }

    if alpha_or_cjk == 0 || (!has_cjk && alpha_or_cjk < 2) {
        return false;
    }

    let script = if has_cjk {
        ScriptKind::Cjk
    } else {
        ScriptKind::NonCjk
    };

    if !has_whitespace {
        if URL_RE.is_match(content)
            || UUID_RE.is_match(content)
            || HEX_RE.is_match(content)
            || PATH_RE.is_match(content)
            || TEMPLATE_INTERP_RE.is_match(content)
        {
            return false;
        }
        // Single tokens containing multiple path separators are treated as paths,
        // while preserving CJK enum labels like "成功/失败/未知".
        if looks_like_multi_slash_path(content, script) {
            return false;
        }
    }

    if has_cjk {
        return true;
    }

    if !has_whitespace && IDENT_RE.is_match(content) && !is_ellipsis_prose(content) {
        return false;
    }

    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScriptKind {
    Cjk,
    NonCjk,
}

fn looks_like_multi_slash_path(content: &str, script: ScriptKind) -> bool {
    let slashes = content.chars().filter(|&c| c == '/' || c == '\\').count();
    if slashes < 2 {
        return false;
    }
    if script == ScriptKind::NonCjk || content.contains('\\') {
        return true;
    }
    if content.starts_with('/')
        || content.starts_with("./")
        || content.starts_with("../")
        || content.starts_with("~/")
    {
        return true;
    }
    // Treat trailing ASCII file extension (e.g. "docs/中文/readme.md") as a path.
    content
        .rsplit('/')
        .next()
        .and_then(|last| last.rsplit_once('.'))
        .is_some_and(|(stem, ext)| {
            !stem.is_empty()
                && !ext.is_empty()
                && ext.len() <= 8
                && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

fn is_ellipsis_prose(content: &str) -> bool {
    content
        .strip_suffix("...")
        .is_some_and(|stem| stem.chars().count() >= 2 && stem.chars().all(char::is_alphabetic))
}

pub(crate) fn is_cjk(ch: char) -> bool {
    matches!(
        ch,
        '\u{3040}'..='\u{30FF}' // Hiragana & Katakana
        | '\u{3400}'..='\u{4DBF}' // CJK Unified Ideographs Extension A
        | '\u{4E00}'..='\u{9FFF}' // CJK Unified Ideographs
        | '\u{AC00}'..='\u{D7AF}' // Hangul Syllables
        | '\u{F900}'..='\u{FAFF}' // CJK Compatibility Ideographs
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_trivial_literals() {
        let rejected = [
            "",
            "\"\"",
            "\"a\"",
            "\"12345\"",
            "\"!@#$%\"",
            "\"https://example.com/api/v1\"",
            "\"http://localhost:8080/foo\"",
            "\"/usr/local/bin/rstrans\"",
            "\"./src/main.rs\"",
            "\"../config.toml\"",
            "\"C:\\Users\\demo\\file.txt\"",
            "\"550e8400-e29b-41d4-a716-446655440000\"",
            "\"deadbeefcafe\"",
            "\"0xDEADBEEF\"",
            "\"#ff00aa\"",
            "\"foo_bar\"",
            "\"camelCaseId\"",
            "\"SCREAMING_CONST\"",
            "\"kebab-case-key\"",
            "\"module::symbol\"",
            "r#\"plain_ident\"#",
            "\"\"\"https://example.org\"\"\"",
            "'./relative/path'",
            "`some.config.key`",
        ];

        for sample in rejected {
            assert!(
                !is_meaningful_string(sample),
                "expected {sample:?} to be filtered out"
            );
        }
    }

    #[test]
    fn keeps_natural_language_prose() {
        let accepted = [
            "\"Failed to connect to database\"",
            "\"Hello, world!\"",
            "r#\"Please restart the editor to apply changes.\"#",
            "\"\"\"Compute the rolling average over a window.\"\"\"",
            "\"用户登录成功\"",
            "\"你好\"",
            "\"Read/write access denied\"",
            "\"Connection timed out after 30 seconds.\"",
        ];

        for sample in accepted {
            assert!(
                is_meaningful_string(sample),
                "expected {sample:?} to be kept"
            );
        }
    }

    #[test]
    fn strips_various_quote_forms() {
        assert_eq!(strip_string_quotes("\"hello\""), "hello", "double quotes");
        assert_eq!(strip_string_quotes("'hello'"), "hello", "single quotes");
        assert_eq!(strip_string_quotes("`hello`"), "hello", "backticks");
        assert_eq!(
            strip_string_quotes("r#\"hello \"world\"\"#"),
            "hello \"world\"",
            "rust raw string"
        );
        assert_eq!(
            strip_string_quotes("f\"\"\"doc text\"\"\""),
            "doc text",
            "python f-string triple quotes"
        );
    }

    #[test]
    fn formats_string_replacements_preserving_delimiters_and_escaping() {
        assert_eq!(
            format_string_replacement_for_language(r#""Say \"hi\"""#, "Say \"yo\"\nnow", "rust"),
            r#""Say \"yo\"\nnow""#,
            "double-quoted string escapes quotes and newlines"
        );
        assert_eq!(
            format_string_replacement_for_language(r"'it\'s ok'", "it's fine", "python"),
            r"'it\'s fine'",
            "single-quoted string escapes apostrophe"
        );
        assert_eq!(
            format_string_replacement_for_language("r#\"raw \"text\"\"#", "new \"# text", "rust"),
            "r##\"new \"# text\"##",
            "rust raw string bumps hash fence on collision"
        );
        assert_eq!(
            format_string_replacement_for_language("\"\"\"hello\"\"\"", "world\"\"\"", "python"),
            "\"\"\"world\\\"\\\"\\\"\"\"\"",
            "triple-quoted string escapes colliding triple quote"
        );
        assert_eq!(
            format_string_replacement_for_language("\"\"\"a\"\"\"", "end\\\"", "python"),
            "\"\"\"end\\\\\\\"\"\"\"",
            "triple-quoted string escapes trailing quote after escaped backslash"
        );
    }

    #[test]
    fn handles_python_raw_triple_quotes_and_trailing_backslash() {
        assert_eq!(
            strip_string_quotes("r\"\"\"doc text\"\"\""),
            "doc text",
            "python raw triple quotes stripped cleanly"
        );
        assert_eq!(
            format_string_replacement_for_language(
                "r\"\"\"line1\nline2\"\"\"",
                "行1\n行2",
                "python"
            ),
            "r\"\"\"行1\n行2\"\"\"",
            "python raw triple quotes preserved for multiline text"
        );
        assert_eq!(
            format_string_replacement_for_language(
                "r\"\"\"say \"hi\"\"\"\"",
                "说 \"你好\" 吧",
                "python"
            ),
            "r\"\"\"说 \"你好\" 吧\"\"\"",
            "python raw triple quotes keep python syntax on inner quote"
        );
        assert_eq!(
            format_string_replacement_for_language(
                "r\"\"\"say \"hi\"\"\"\"",
                "说 \"你好\"",
                "python"
            ),
            "\"\"\"说 \"你好\\\"\"\"\"",
            "python raw triple quote drops r prefix and escapes trailing quote"
        );
        assert_eq!(
            format_string_replacement_for_language("r\"\"\"foo\"\"\"", "abc\\", "python"),
            "\"\"\"abc\\\\\"\"\"",
            "python raw triple quote drops r prefix on odd trailing backslash"
        );
        assert_eq!(
            format_string_replacement_for_language("r'foo'", "abc\\", "python"),
            "'abc\\\\'",
            "python raw single-quoted string drops r prefix on odd trailing backslash"
        );
        assert_eq!(
            format_string_replacement_for_language("r\"foo\"", "abc\\", "python"),
            "\"abc\\\\\"",
            "python raw double-quoted string drops r prefix on odd trailing backslash"
        );
        assert_eq!(
            format_string_replacement_for_language("r\"foo\"", "abc\\", "rust"),
            "r\"abc\\\"",
            "rust raw string keeps literal trailing backslash"
        );
    }

    #[test]
    fn handles_cpp_raw_c_prefixes_and_go_backticks() {
        assert_eq!(
            strip_string_quotes(r#"R"(hello world)""#),
            "hello world",
            "C++ raw string stripped"
        );
        assert_eq!(
            format_string_replacement_for_language(r#"R"(hello world)""#, "你好世界", "cpp"),
            r#"R"(你好世界)""#,
            "C++ raw string preserves delimiters"
        );
        assert_eq!(
            format_string_replacement_for_language(r#"R"tag(hello)tag""#, "a)tag\"b", "cpp"),
            "R\"rs0(a)tag\"b)rs0\"",
            "C++ raw string bumps colliding delimiter"
        );
        assert_eq!(
            format_string_replacement_for_language(r#"L"hello world""#, "你好世界", "cpp"),
            r#"L"你好世界""#,
            "wide string prefix and quotes preserved"
        );
        assert_eq!(
            format_string_replacement_for_language(r#"u8"hello world""#, "你好世界", "cpp"),
            r#"u8"你好世界""#,
            "u8 prefix and quotes preserved"
        );
        assert_eq!(
            format_string_replacement_for_language(r#"c"hello world""#, "你好世界", "rust"),
            r#"c"你好世界""#,
            "Rust c-string prefix and quotes preserved"
        );
        assert_eq!(
            format_string_replacement_for_language(r##"cr#"hello"#"##, "a\"#b", "rust"),
            "cr##\"a\"#b\"##",
            "Rust raw c-string bumps hash fence"
        );
        assert_eq!(
            format_string_replacement_for_language("unquoted", "translated", "rust"),
            "unquoted",
            "unrecognized literal returns raw_text unchanged"
        );
        assert_eq!(
            format_string_replacement_for_language("`a\\nb`", "甲\\n乙", "go"),
            "`甲\\n乙`",
            "Go raw string keeps literal backslashes"
        );
        assert_eq!(
            format_string_replacement_for_language("`a`", "甲`乙", "go"),
            "\"甲`乙\"",
            "Go raw string containing backtick converts to double-quoted string"
        );
    }

    #[test]
    fn filters_cjk_paths_and_urls_while_keeping_ellipsis_and_single_cjk() {
        assert!(
            !is_meaningful_string("\"/Users/demo/文档/report.pdf\""),
            "CJK path rejected"
        );
        assert!(
            !is_meaningful_string("\"docs/中文/readme.md\""),
            "relative CJK path with extension rejected"
        );
        assert!(
            is_meaningful_string("\"成功/失败/未知\""),
            "slash-separated CJK labels preserved"
        );
        assert!(
            !is_meaningful_string("`${user.id}`"),
            "pure template interpolation rejected"
        );
        assert!(
            !is_meaningful_string("\"https://example.com/文档\""),
            "CJK URL rejected"
        );
        assert!(
            is_meaningful_string("\"Loading...\""),
            "ellipsis status word accepted"
        );
        assert!(
            is_meaningful_string("\"是\""),
            "single-char CJK UI label accepted"
        );
        assert!(
            !is_meaningful_string("\"a\""),
            "single-char ASCII still rejected"
        );
    }

    #[test]
    fn format_rust_raw_string_and_triple_quotes_edge_cases() {
        assert_eq!(
            format_string_replacement_for_language("r\"hello\"", "包含 \"### 引号", "rust"),
            "r####\"包含 \"### 引号\"####",
            "Rust raw string must pick fence strictly longer than longest embedded quote-hash run"
        );
        assert_eq!(
            format_string_replacement_for_language("r#\"a\"#", "普通文本", "rust"),
            "r#\"普通文本\"#",
            "Rust raw string preserves existing hash count when no collision exists"
        );
        assert_eq!(
            format_string_replacement_for_language(
                "\"\"\"hello\"\"\"",
                "包含 \"\"\" 三引号",
                "python"
            ),
            "\"\"\"包含 \\\"\\\"\\\" 三引号\"\"\"",
            "Python triple double-quoted string escapes embedded delimiter"
        );
        assert_eq!(
            format_string_replacement_for_language("'''hello'''", "包含 ''' 三引号", "python"),
            "'''包含 \\'\\'\\' 三引号'''",
            "Python triple single-quoted string escapes embedded delimiter"
        );
    }

    #[test]
    fn handles_python_br_triple_python_r_paren_csharp_prefixes_and_meaningful_content() {
        assert_eq!(
            strip_string_quotes("br\"\"\"hello\"\"\""),
            "hello",
            "Python br triple-quoted string stripped cleanly"
        );
        assert_eq!(
            format_string_replacement_for_language("br\"\"\"hello\"\"\"", "world", "python"),
            "br\"\"\"world\"\"\"",
            "Python br triple-quoted string preserves delimiters"
        );
        assert_eq!(
            format_string_replacement_for_language("R\"(hello)\"", "a)\"b", "python"),
            "\"a)\\\"b\"",
            "Python R\"(...)\" with )\" in translation escapes quote instead of C++ raw syntax"
        );
        assert_eq!(
            strip_string_quotes(r#"@"C:\dir\""#),
            r"C:\dir\",
            "C# verbatim prefix stripped"
        );
        assert_eq!(
            strip_string_quotes(r#"$@"hello {name}""#),
            "hello {name}",
            "C# $@ interpolated verbatim prefix stripped"
        );
        assert_eq!(
            strip_string_quotes(r#"@$"hello {name}""#),
            "hello {name}",
            "C# @$ interpolated verbatim prefix stripped"
        );
        let stripped = strip_string_quotes("r#\"\"hello world\"\"#");
        assert_eq!(stripped, "\"hello world\"", "inner quotes preserved once");
        assert!(
            is_meaningful_content(stripped),
            "is_meaningful_content accepts already-unquoted content with inner quotes"
        );
        assert!(
            !is_meaningful_content("plain_ident"),
            "is_meaningful_content still filters identifiers"
        );
    }
}
