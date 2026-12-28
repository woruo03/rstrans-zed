//! Trivial string literal filtering and quote stripping.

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
    Regex::new(r"^(?:\$\{[^}]+\}|\{\{[^}]+\}\}|[%#]\{[^}]+\}|\{[A-Za-z0-9_.:?<>^+#\-]+\})$")
        .expect("valid")
});

/// Strip outer string literal delimiters (quotes, backticks, triple quotes, and
/// language prefixes such as Rust `r#"..."#`, C++ `R"(...)"`, or Python `f"""..."""`).
#[cfg(test)]
fn strip_string_quotes(raw: &str) -> &str {
    strip_string_quotes_for_language(raw, "")
}

/// Strip outer string literal delimiters using `language_id` so Python uppercase raw
/// strings (`R"(...)"`, `R"""(...)"""`) are never misinterpreted as C++ raw strings.
pub(crate) fn strip_string_quotes_for_language<'a>(raw: &'a str, language_id: &str) -> &'a str {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "";
    }

    let lang = language_id.trim();
    if (lang.eq_ignore_ascii_case("lua") || lang.eq_ignore_ascii_case("cmake"))
        && let Some(content) = strip_long_brackets(trimmed)
    {
        return content;
    }

    if !is_python_language(language_id) {
        // C++ raw strings: R"delim(...)delim", u8R"(...)", LR"(...)", uR"(...)", UR"(...)"
        if let Some(content) = parse_cpp_raw_string(trimmed) {
            return content;
        }

        // Rust raw strings: r"...", r#"..."#, br#"..."#, cr#"..."#
        if let Some(content) = parse_rust_raw_string(trimmed) {
            return content;
        }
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

fn strip_long_brackets(trimmed: &str) -> Option<&str> {
    let (open_len, eq_count) = crate::merge::match_long_bracket_open(trimmed)?;
    let after_open = trimmed.get(open_len..)?;
    let close = crate::merge::format_long_bracket_close(eq_count);
    after_open.strip_suffix(close.as_str())
}

fn is_python_language(language_id: &str) -> bool {
    let trimmed = language_id.trim();
    trimmed.eq_ignore_ascii_case("python") || trimmed.eq_ignore_ascii_case("py")
}

fn parse_cpp_raw_string(trimmed: &str) -> Option<&str> {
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
    body_and_close
        .strip_suffix('"')?
        .strip_suffix(delim)?
        .strip_suffix(')')
}

fn is_python_raw_triple_quote(after_hashes: &str) -> bool {
    after_hashes.len() >= 6
        && ((after_hashes.starts_with("\"\"\"") && after_hashes.ends_with("\"\"\""))
            || (after_hashes.starts_with("'''") && after_hashes.ends_with("'''")))
}

fn parse_rust_raw_string(trimmed: &str) -> Option<&str> {
    let rest = trimmed
        .strip_prefix("br")
        .or_else(|| trimmed.strip_prefix("cr"))
        .or_else(|| trimmed.strip_prefix('r'))?;
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    let after_hashes = &rest[hashes..];
    // Leave Python raw triple-quoted strings (r"""...""" / br"""...""" / r'''...''') to triple-quote handling.
    if hashes == 0 && is_python_raw_triple_quote(after_hashes) {
        return None;
    }
    let inner = after_hashes.strip_prefix('"')?;
    let suffix = &rest[..hashes];
    inner.strip_suffix(suffix)?.strip_suffix('"')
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

/// Return `true` if already-unquoted string literal content contains
/// natural-language text worth translating.
///
/// Rejects empty strings, ASCII strings with fewer than two alphabetic characters,
/// URLs, file paths, hex literals, UUIDs, pure numbers/symbols, and single
/// identifiers without spaces or CJK prose.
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

    if TEMPLATE_INTERP_RE.is_match(content) {
        return false;
    }

    if !has_whitespace {
        if URL_RE.is_match(content)
            || UUID_RE.is_match(content)
            || HEX_RE.is_match(content)
            || PATH_RE.is_match(content)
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

fn is_cjk(ch: char) -> bool {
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
                !is_meaningful_content(strip_string_quotes(sample)),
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
                is_meaningful_content(strip_string_quotes(sample)),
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
        assert_eq!(
            strip_string_quotes_for_language("r\"\"\"doc text\"\"\"", "python"),
            "doc text",
            "python raw triple quotes stripped cleanly"
        );
        assert_eq!(
            strip_string_quotes_for_language("R\"(Note: restart)\"", "python"),
            "(Note: restart)",
            "python uppercase raw string keeps outer parentheses"
        );
        assert_eq!(
            strip_string_quotes_for_language("R\"\"\"(hello world)\"\"\"", "python"),
            "(hello world)",
            "python uppercase raw triple-quoted string keeps outer parentheses"
        );
        assert_eq!(
            strip_string_quotes_for_language(r#"R"(hello world)""#, "cpp"),
            "hello world",
            "C++ raw string stripped"
        );
        assert_eq!(
            strip_string_quotes("br\"\"\"hello\"\"\""),
            "hello",
            "Python br triple-quoted string stripped cleanly"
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

    #[test]
    fn filters_cjk_paths_and_urls_while_keeping_ellipsis_and_single_cjk() {
        assert!(
            !is_meaningful_content(strip_string_quotes("\"/Users/demo/文档/report.pdf\"")),
            "CJK path rejected"
        );
        assert!(
            !is_meaningful_content(strip_string_quotes("\"docs/中文/readme.md\"")),
            "relative CJK path with extension rejected"
        );
        assert!(
            is_meaningful_content(strip_string_quotes("\"成功/失败/未知\"")),
            "slash-separated CJK labels preserved"
        );
        assert!(
            !is_meaningful_content(strip_string_quotes("`${user.id}`")),
            "pure template interpolation rejected"
        );
        assert!(
            !is_meaningful_content("{{ user.name }}"),
            "spaced template interpolation rejected"
        );
        assert!(
            !is_meaningful_content("${ a + b }"),
            "spaced dollar-brace interpolation rejected"
        );
        assert!(
            !is_meaningful_content(strip_string_quotes_for_language("[[plain_ident]]", "lua")),
            "lua long-bracket identifier rejected after delimiter stripping"
        );
        assert_eq!(
            strip_string_quotes_for_language("[=[hello world]=]", "lua"),
            "hello world",
            "lua leveled long-bracket stripped"
        );
        assert!(
            !is_meaningful_content(strip_string_quotes("\"https://example.com/文档\"")),
            "CJK URL rejected"
        );
        assert!(
            is_meaningful_content(strip_string_quotes("\"Loading...\"")),
            "ellipsis status word accepted"
        );
        assert!(
            is_meaningful_content(strip_string_quotes("\"是\"")),
            "single-char CJK UI label accepted"
        );
        assert!(
            !is_meaningful_content(strip_string_quotes("\"a\"")),
            "single-char ASCII still rejected"
        );
    }

    #[test]
    fn strips_cpp_and_rust_raw_delimiters_and_rejects_malformed_brackets() {
        for (raw, expected) in [
            (r#"R"TAG(hello (world))TAG""#, "hello (world)"),
            (r#"u8R"(utf8 text)""#, "utf8 text"),
            (r#"LR"(wide text)""#, "wide text"),
            (r#"uR"(u16 text)""#, "u16 text"),
            (r#"UR"(u32 text)""#, "u32 text"),
        ] {
            assert_eq!(
                strip_string_quotes_for_language(raw, "cpp"),
                expected,
                "C++ raw string should strip cleanly: {raw}"
            );
        }

        for invalid in [
            r#"R"12345678901234567(hi)12345678901234567""#,
            r#"R"a b(hi)a b""#,
            r#"R"a\b(hi)a\b""#,
        ] {
            assert_eq!(
                parse_cpp_raw_string(invalid),
                None,
                "invalid C++ raw delimiter must be rejected by parse_cpp_raw_string: {invalid}"
            );
        }

        assert_eq!(strip_string_quotes("cr#\"c raw\"#"), "c raw");
        assert_eq!(strip_string_quotes("br#\"byte raw\"#"), "byte raw");
        assert_eq!(strip_string_quotes("r\"plain raw\""), "plain raw");

        assert_eq!(
            strip_string_quotes_for_language("[[unclosed", "lua"),
            "[[unclosed"
        );
        assert_eq!(
            strip_string_quotes_for_language("[=[mismatch]]", "lua"),
            "[=[mismatch]]"
        );

        assert!(
            !is_meaningful_content("文档\\说明\\readme"),
            "backslash-separated CJK path must be rejected"
        );
    }

    #[test]
    fn strips_cmake_long_brackets_and_filters_single_brace_format_placeholders() {
        assert_eq!(
            strip_string_quotes_for_language("[=[hello world]=]", "cmake"),
            "hello world",
            "cmake leveled long-bracket stripped"
        );
        assert_eq!(
            strip_string_quotes_for_language("[[plain_ident]]", "cmake"),
            "plain_ident",
            "cmake double-bracket stripped"
        );
        assert!(
            !is_meaningful_content(strip_string_quotes_for_language("[[plain_ident]]", "cmake")),
            "cmake long-bracket identifier rejected after delimiter stripping"
        );

        for placeholder in [
            "{name}",
            "{err:?}",
            "{0:.2f}",
            "{count:>4}",
            "{val:#x}",
            "{user.name}",
        ] {
            assert!(
                !is_meaningful_content(placeholder),
                "standalone format placeholder {placeholder:?} should be filtered out"
            );
        }

        for prose in ["{hello world}", "{你好}", "Hello {name}!"] {
            assert!(
                is_meaningful_content(prose),
                "natural-language brace text {prose:?} should be preserved"
            );
        }
    }
}
