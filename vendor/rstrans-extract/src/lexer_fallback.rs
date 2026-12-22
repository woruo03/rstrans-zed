//! Quote-aware state-machine fallback lexer for languages without tree-sitter grammars.

use crate::filter::strip_string_quotes;
use crate::line_index::LineIndex;
use crate::merge::{CommentKind, RawComment, StringSpan};
use crate::ts_parser::ExtractedSpans;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SingleQuoteMode {
    Backslash,
    Doubled,
    Literal,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NestedBlockMode {
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HashBoundary {
    Any,
    LineStartOrSpace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DoubleQuoteMode {
    Backslash,
    BacktickEscape,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NewlineBehavior {
    TerminateOnNewline,
    AllowMultiline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EscapeStyle {
    Backslash,
    Backtick,
    Doubled,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TripleQuoteConfig {
    double: Option<EscapeStyle>,
    single: Option<EscapeStyle>,
}

impl TripleQuoteConfig {
    const DISABLED: Self = Self {
        double: None,
        single: None,
    };
}

#[derive(Debug, Clone)]
struct LexerProfile {
    line_markers: &'static [&'static str],
    block_markers: &'static [(&'static str, &'static str)],
    nested_block: NestedBlockMode,
    double_quote: DoubleQuoteMode,
    single_quote: SingleQuoteMode,
    backtick_strings: BacktickMode,
    triple_quotes: TripleQuoteConfig,
    hash_boundary: HashBoundary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BacktickMode {
    Enabled,
    Disabled,
}

impl LexerProfile {
    #[expect(
        clippy::too_many_arguments,
        reason = "internal static table constructor for lexer profiles"
    )]
    fn preset(
        line_markers: &'static [&'static str],
        block_markers: &'static [(&'static str, &'static str)],
        nested_block: NestedBlockMode,
        double_quote: DoubleQuoteMode,
        single_quote: SingleQuoteMode,
        backtick_strings: BacktickMode,
        triple_quotes: TripleQuoteConfig,
        hash_boundary: HashBoundary,
    ) -> Self {
        Self {
            line_markers,
            block_markers,
            nested_block,
            double_quote,
            single_quote,
            backtick_strings,
            triple_quotes,
            hash_boundary,
        }
    }

    fn for_language(language_id: &str) -> Self {
        let id = language_id.trim().to_ascii_lowercase();
        if let Some(profile) = Self::markup_or_data_profile(&id) {
            return profile;
        }
        Self::code_profile(&id)
    }

    fn markup_or_data_profile(id: &str) -> Option<Self> {
        let profile = match id {
            "html" | "xml" | "svg" | "vue" | "svelte" | "markdown" | "md" => Self::preset(
                &[],
                &[("<!--", "-->")],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::Disabled,
                SingleQuoteMode::Disabled,
                BacktickMode::Disabled,
                TripleQuoteConfig::DISABLED,
                HashBoundary::Any,
            ),
            "css" => Self::preset(
                &[],
                &[("/*", "*/")],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Backslash,
                BacktickMode::Disabled,
                TripleQuoteConfig::DISABLED,
                HashBoundary::Any,
            ),
            "yaml" | "yml" => Self::preset(
                &["#"],
                &[],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Doubled,
                BacktickMode::Disabled,
                TripleQuoteConfig::DISABLED,
                HashBoundary::LineStartOrSpace,
            ),
            "toml" => Self::preset(
                &["#"],
                &[],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Literal,
                BacktickMode::Disabled,
                TripleQuoteConfig {
                    double: Some(EscapeStyle::Backslash),
                    single: Some(EscapeStyle::None),
                },
                HashBoundary::LineStartOrSpace,
            ),
            "ini" | "properties" => Self::preset(
                &[";", "#"],
                &[],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Backslash,
                BacktickMode::Disabled,
                TripleQuoteConfig::DISABLED,
                HashBoundary::LineStartOrSpace,
            ),
            _ => return None,
        };
        Some(profile)
    }

    fn code_profile(id: &str) -> Self {
        if let Some(profile) = Self::hash_or_paren_profile(id) {
            return profile;
        }
        Self::slash_or_dash_profile(id)
    }

    fn hash_or_paren_profile(id: &str) -> Option<Self> {
        let profile = match id {
            "elixir" | "ex" => Self::preset(
                &["#"],
                &[],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Backslash,
                BacktickMode::Enabled,
                TripleQuoteConfig {
                    double: Some(EscapeStyle::Backslash),
                    single: Some(EscapeStyle::Backslash),
                },
                HashBoundary::Any,
            ),
            "julia" => Self::preset(
                &["#"],
                &[],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Backslash,
                BacktickMode::Enabled,
                TripleQuoteConfig {
                    double: Some(EscapeStyle::Backslash),
                    single: None,
                },
                HashBoundary::Any,
            ),
            "powershell" | "ps1" => Self::preset(
                &["#"],
                &[("<#", "#>")],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::BacktickEscape,
                SingleQuoteMode::Doubled,
                BacktickMode::Disabled,
                TripleQuoteConfig::DISABLED,
                HashBoundary::Any,
            ),
            "terraform" | "hcl" => Self::preset(
                &["#", "//"],
                &[("/*", "*/")],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Disabled,
                BacktickMode::Disabled,
                TripleQuoteConfig::DISABLED,
                HashBoundary::Any,
            ),
            "ruby" | "rb" | "perl" | "pl" | "r" | "makefile" | "dockerfile" | "cmake" | "nix"
            | "graphql" => Self::preset(
                &["#"],
                &[],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Backslash,
                BacktickMode::Enabled,
                TripleQuoteConfig::DISABLED,
                HashBoundary::Any,
            ),
            "lisp" | "scheme" | "elisp" => Self::preset(
                &[";;", ";"],
                &[("#|", "|#")],
                NestedBlockMode::Enabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Disabled,
                BacktickMode::Disabled,
                TripleQuoteConfig::DISABLED,
                HashBoundary::Any,
            ),
            "clojure" | "clj" | "asm" | "nasm" => Self::preset(
                &[";;", ";"],
                &[],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Disabled,
                BacktickMode::Disabled,
                TripleQuoteConfig::DISABLED,
                HashBoundary::Any,
            ),
            "latex" | "tex" | "matlab" | "erlang" | "prolog" => Self::preset(
                &["%%", "%"],
                &[],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Disabled,
                BacktickMode::Disabled,
                TripleQuoteConfig::DISABLED,
                HashBoundary::Any,
            ),
            _ => return None,
        };
        Some(profile)
    }

    fn slash_or_dash_profile(id: &str) -> Self {
        match id {
            "sql" => Self::preset(
                &["--"],
                &[("/*", "*/")],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Doubled,
                BacktickMode::Enabled,
                TripleQuoteConfig::DISABLED,
                HashBoundary::Any,
            ),
            "lua" => Self::preset(
                &["--"],
                &[("--[[", "]]")],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Backslash,
                BacktickMode::Disabled,
                TripleQuoteConfig::DISABLED,
                HashBoundary::Any,
            ),
            "haskell" | "hs" | "elm" => Self::preset(
                &["--"],
                &[("{-", "-}")],
                NestedBlockMode::Enabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Backslash,
                BacktickMode::Disabled,
                TripleQuoteConfig::DISABLED,
                HashBoundary::Any,
            ),
            "php" => Self::preset(
                &["//", "#"],
                &[("/**", "*/"), ("/*", "*/")],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Backslash,
                BacktickMode::Enabled,
                TripleQuoteConfig::DISABLED,
                HashBoundary::Any,
            ),
            "csharp" | "cs" | "kotlin" | "kt" | "scala" => Self::preset(
                &["///", "//!", "//"],
                &[("/**", "*/"), ("/*!", "*/"), ("/*", "*/")],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Backslash,
                BacktickMode::Disabled,
                TripleQuoteConfig {
                    double: Some(EscapeStyle::None),
                    single: None,
                },
                HashBoundary::Any,
            ),
            "swift" => Self::preset(
                &["///", "//!", "//"],
                &[("/**", "*/"), ("/*!", "*/"), ("/*", "*/")],
                NestedBlockMode::Enabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Backslash,
                BacktickMode::Disabled,
                TripleQuoteConfig {
                    double: Some(EscapeStyle::Backslash),
                    single: None,
                },
                HashBoundary::Any,
            ),
            "dart" | "groovy" => Self::preset(
                &["///", "//!", "//"],
                &[("/**", "*/"), ("/*!", "*/"), ("/*", "*/")],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Backslash,
                BacktickMode::Disabled,
                TripleQuoteConfig {
                    double: Some(EscapeStyle::Backslash),
                    single: Some(EscapeStyle::Backslash),
                },
                HashBoundary::Any,
            ),
            // C-style default (scss, less, jsonc, etc.)
            _ => Self::preset(
                &["///", "//!", "//"],
                &[("/**", "*/"), ("/*!", "*/"), ("/*", "*/")],
                NestedBlockMode::Disabled,
                DoubleQuoteMode::Backslash,
                SingleQuoteMode::Backslash,
                BacktickMode::Enabled,
                TripleQuoteConfig::DISABLED,
                HashBoundary::Any,
            ),
        }
    }
}

/// Extract comments and string literals using a quote-aware fallback state machine.
pub fn extract_with_fallback(
    language_id: &str,
    text: &str,
    line_index: &LineIndex,
) -> ExtractedSpans {
    let profile = LexerProfile::for_language(language_id);
    let bytes = text.as_bytes();
    let len = bytes.len();

    let mut comments = Vec::new();
    let mut strings = Vec::new();
    let mut pos = 0_usize;

    while pos < len {
        // 1. Triple-quoted strings before single/double quotes.
        let triple_end = profile
            .triple_quotes
            .double
            .and_then(|esc| scan_triple_quote(text, pos, "\"\"\"", esc))
            .or_else(|| {
                profile
                    .triple_quotes
                    .single
                    .and_then(|esc| scan_triple_quote(text, pos, "'''", esc))
            });
        if let Some(end) = triple_end {
            push_string(&mut strings, pos..end, text, line_index);
            pos = end;
            continue;
        }

        // 2. Quoted strings (must win over comment markers so "https://..." stays a string).
        if let Some(end) = try_scan_string(bytes, pos, &profile) {
            push_string(&mut strings, pos..end, text, line_index);
            pos = end;
            continue;
        }

        // 3. Block comments (checked before line comments so Lua `--[[` beats `--`).
        if let Some((open, close)) = match_block_open(text, pos, profile.block_markers) {
            let end = scan_block_comment_end(text, pos, open, close, profile.nested_block);
            let raw = text[pos..end].trim_end_matches(['\r', '\n']);
            if !raw.is_empty() {
                let trimmed_end = pos + raw.len();
                comments.push(RawComment {
                    byte_range: pos..trimmed_end,
                    start_line: line_index.offset_to_position(pos).line,
                    end_line: line_index.offset_to_position(trimmed_end).line,
                    kind: CommentKind::Block {
                        open: open.to_owned(),
                        close: close.to_owned(),
                    },
                    text: raw.to_owned(),
                });
            }
            pos = end;
            continue;
        }

        // 4. Line comments.
        if let Some(marker) = match_line_marker(text, pos, &profile) {
            let mut end = pos + marker.len();
            while end < len && bytes[end] != b'\n' {
                end += 1;
            }
            let content_end = if end > pos && bytes[end - 1] == b'\r' {
                end - 1
            } else {
                end
            };
            let raw = &text[pos..content_end];
            let line = line_index.offset_to_position(pos).line;
            comments.push(RawComment {
                byte_range: pos..content_end,
                start_line: line,
                end_line: line,
                kind: CommentKind::Line {
                    prefix: marker.to_owned(),
                },
                text: raw.to_owned(),
            });
            pos = if end < len { end + 1 } else { end };
            continue;
        }

        pos = next_char_boundary(text, pos);
    }

    ExtractedSpans { comments, strings }
}

fn scan_block_comment_end(
    text: &str,
    start: usize,
    open: &str,
    close: &str,
    nested: NestedBlockMode,
) -> usize {
    let search_start = start + open.len();
    if nested == NestedBlockMode::Disabled || open == close {
        return text[search_start..]
            .find(close)
            .map_or(text.len(), |rel| search_start + rel + close.len());
    }

    let nest_open = if matches!(open, "/**" | "/*!") {
        "/*"
    } else {
        open
    };
    let mut depth = 1_usize;
    let mut pos = search_start;
    let len = text.len();
    while pos < len {
        let rest = &text[pos..];
        if rest.starts_with(nest_open) {
            depth += 1;
            pos += nest_open.len();
            continue;
        }
        if rest.starts_with(close) {
            depth -= 1;
            pos += close.len();
            if depth == 0 {
                return pos;
            }
            continue;
        }
        pos = next_char_boundary(text, pos);
    }
    len
}

fn scan_triple_quote(text: &str, start: usize, delim: &str, escape: EscapeStyle) -> Option<usize> {
    if !text[start..].starts_with(delim) {
        return None;
    }
    let body_start = start + delim.len();
    let bytes = text.as_bytes();
    let mut pos = body_start;
    while pos < bytes.len() {
        match escape {
            EscapeStyle::Backslash if bytes[pos] == b'\\' && pos + 1 < bytes.len() => {
                pos = if bytes.get(pos + 1..pos + 3) == Some(b"\r\n") {
                    pos + 3
                } else {
                    next_char_boundary(text, pos + 1)
                };
                continue;
            }
            EscapeStyle::Backtick if bytes[pos] == b'`' && pos + 1 < bytes.len() => {
                pos = if bytes.get(pos + 1..pos + 3) == Some(b"\r\n") {
                    pos + 3
                } else {
                    next_char_boundary(text, pos + 1)
                };
                continue;
            }
            EscapeStyle::Doubled
                if text[pos..].starts_with(delim)
                    && text[pos + delim.len()..].starts_with(delim) =>
            {
                pos += delim.len() * 2;
                continue;
            }
            _ => {}
        }
        if text[pos..].starts_with(delim) {
            return Some(pos + delim.len());
        }
        pos = next_char_boundary(text, pos);
    }
    None
}

fn try_scan_string(bytes: &[u8], pos: usize, profile: &LexerProfile) -> Option<usize> {
    let ch = bytes[pos];
    if ch == b'"' && profile.double_quote != DoubleQuoteMode::Disabled {
        let escape = match profile.double_quote {
            DoubleQuoteMode::BacktickEscape => EscapeStyle::Backtick,
            DoubleQuoteMode::Backslash | DoubleQuoteMode::Disabled => EscapeStyle::Backslash,
        };
        return scan_delimited_string(
            bytes,
            pos,
            b'"',
            escape,
            NewlineBehavior::TerminateOnNewline,
        );
    }
    if ch == b'\'' && profile.single_quote != SingleQuoteMode::Disabled {
        let escape = match profile.single_quote {
            SingleQuoteMode::Doubled => EscapeStyle::Doubled,
            SingleQuoteMode::Literal => EscapeStyle::None,
            SingleQuoteMode::Backslash | SingleQuoteMode::Disabled => EscapeStyle::Backslash,
        };
        return scan_delimited_string(
            bytes,
            pos,
            b'\'',
            escape,
            NewlineBehavior::TerminateOnNewline,
        );
    }
    if ch == b'`' && profile.backtick_strings == BacktickMode::Enabled {
        return scan_delimited_string(
            bytes,
            pos,
            b'`',
            EscapeStyle::Backslash,
            NewlineBehavior::AllowMultiline,
        );
    }
    None
}

fn scan_delimited_string(
    bytes: &[u8],
    start: usize,
    quote: u8,
    escape: EscapeStyle,
    newline_behavior: NewlineBehavior,
) -> Option<usize> {
    let mut pos = start + 1;
    while pos < bytes.len() {
        let b = bytes[pos];
        if newline_behavior == NewlineBehavior::TerminateOnNewline && (b == b'\n' || b == b'\r') {
            return None;
        }
        match escape {
            EscapeStyle::Backslash if b == b'\\' => {
                if bytes.get(pos + 1..pos + 3) == Some(b"\r\n") {
                    pos += 3;
                } else {
                    pos = (pos + 2).min(bytes.len());
                }
                continue;
            }
            EscapeStyle::Backtick if b == b'`' => {
                if bytes.get(pos + 1..pos + 3) == Some(b"\r\n") {
                    pos += 3;
                } else {
                    pos = (pos + 2).min(bytes.len());
                }
                continue;
            }
            EscapeStyle::Doubled
                if b == quote && pos + 1 < bytes.len() && bytes[pos + 1] == quote =>
            {
                pos += 2;
                continue;
            }
            _ => {}
        }
        if b == quote {
            return Some(pos + 1);
        }
        pos += 1;
    }
    None
}

fn match_block_open<'a>(
    text: &str,
    pos: usize,
    markers: &'a [(&'static str, &'static str)],
) -> Option<(&'a str, &'a str)> {
    let rest = &text[pos..];
    for &(open, close) in markers {
        if rest.starts_with(open) {
            // Avoid matching empty `/**/` as `open = "/**"`, which would miss `*/` and eat to EOF.
            if open == "/**" && rest.starts_with("/**/") {
                continue;
            }
            return Some((open, close));
        }
    }
    None
}

fn match_line_marker(text: &str, pos: usize, profile: &LexerProfile) -> Option<&'static str> {
    let rest = &text[pos..];
    for &marker in profile.line_markers {
        if rest.starts_with(marker) {
            if marker == "///" && rest.starts_with("////") {
                continue;
            }
            if marker == "#" && profile.hash_boundary == HashBoundary::LineStartOrSpace {
                let valid =
                    pos == 0 || matches!(text.as_bytes()[pos - 1], b' ' | b'\t' | b'\n' | b'\r');
                if !valid {
                    continue;
                }
            }
            return Some(marker);
        }
    }
    None
}

fn push_string(
    strings: &mut Vec<StringSpan>,
    byte_range: std::ops::Range<usize>,
    text: &str,
    line_index: &LineIndex,
) {
    if let Some(raw) = text.get(byte_range.start..byte_range.end) {
        strings.push(StringSpan {
            range: line_index.byte_range_to_range(byte_range.start..byte_range.end),
            content: strip_string_quotes(raw).to_owned(),
            raw_text: raw.to_owned(),
            byte_range,
        });
    }
}

fn next_char_boundary(text: &str, pos: usize) -> usize {
    let mut next = pos + 1;
    while next < text.len() && !text.is_char_boundary(next) {
        next += 1;
    }
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_csharp_jsonc_and_strings_with_comment_markers() {
        let src = "// C# comment\nvar url = \"https://example.com /* not comment */\";\n/* real block */\n";
        let idx = LineIndex::new(src);
        let cs = extract_with_fallback("csharp", src, &idx);
        assert_eq!(cs.comments.len(), 2, "only 2 real C# comments");
        assert!(
            cs.comments.iter().all(|c| !c.text.contains("example.com")),
            "URL string ignored"
        );

        let jsonc = "{\n  \"endpoint\": \"https://api.example.com\", // real comment\n  \"note\": \"// fake\"\n}\n";
        let j_idx = LineIndex::new(jsonc);
        let j = extract_with_fallback("jsonc", jsonc, &j_idx);
        assert_eq!(j.comments.len(), 1, "only trailing jsonc comment");
        assert_eq!(j.comments[0].text, "// real comment", "exact comment text");
    }

    #[test]
    fn handles_sql_doubled_quotes_and_comments() {
        let src = "SELECT 'it''s -- not a comment' FROM users; -- real sql comment\n/* block */\n";
        let idx = LineIndex::new(src);
        let extracted = extract_with_fallback("sql", src, &idx);
        assert_eq!(
            extracted.comments.len(),
            2,
            "expected -- and /* */ comments"
        );
        assert_eq!(
            extracted.comments[0].text, "-- real sql comment",
            "escaped SQL quote did not break lexer"
        );
    }

    #[test]
    fn handles_lua_block_and_line_comments() {
        let src = "local s = \"-- not lua comment\"\n--[[ block\ncomment ]]\n-- single\n";
        let idx = LineIndex::new(src);
        let extracted = extract_with_fallback("lua", src, &idx);
        assert_eq!(extracted.comments.len(), 2, "block + line lua comments");
        assert_eq!(
            extracted.comments[0].kind,
            CommentKind::Block {
                open: "--[[".to_owned(),
                close: "]]".to_owned(),
            },
            "lua block comment delimiter"
        );
        assert_eq!(extracted.comments[1].text, "-- single", "lua line comment");
    }

    #[test]
    fn handles_yaml_toml_and_html() {
        let yaml = "color: \"#ff00aa\"\nurl: https://example.com#frag\nname: '#not-comment' # real yaml comment\n";
        let y_idx = LineIndex::new(yaml);
        let y = extract_with_fallback("yaml", yaml, &y_idx);
        assert_eq!(y.comments.len(), 1, "only real yaml comment");
        assert_eq!(
            y.comments[0].text, "# real yaml comment",
            "yaml comment text"
        );

        let toml = "url = \"https://example.com#frag\" # real toml comment\n";
        let t_idx = LineIndex::new(toml);
        let t = extract_with_fallback("toml", toml, &t_idx);
        assert_eq!(t.comments.len(), 1, "only real toml comment");

        let html = "<p>It's a \"test</p><!-- real html comment -->\n";
        let h_idx = LineIndex::new(html);
        let h = extract_with_fallback("html", html, &h_idx);
        assert_eq!(h.comments.len(), 1, "only real html comment");
        assert_eq!(
            h.comments[0].text, "<!-- real html comment -->",
            "html apostrophe and stray quote did not swallow comment"
        );

        let yaml_apos = "note: don't break # apostrophe yaml comment\n";
        let apos_idx = LineIndex::new(yaml_apos);
        let apos_extracted = extract_with_fallback("yaml", yaml_apos, &apos_idx);
        assert_eq!(
            apos_extracted.comments.len(),
            1,
            "apostrophe must not swallow yaml comment"
        );
        assert_eq!(
            apos_extracted.comments[0].text, "# apostrophe yaml comment",
            "yaml comment after apostrophe preserved"
        );
    }

    #[test]
    fn empty_jsdoc_does_not_swallow_rest_of_file() {
        for lang in ["csharp", "php"] {
            let src = "/**/\n// real comment\n";
            let idx = LineIndex::new(src);
            let extracted = extract_with_fallback(lang, src, &idx);
            assert_eq!(
                extracted.comments.len(),
                2,
                "{lang}: empty /**/ and trailing // comment both kept: {:?}",
                extracted.comments
            );
            assert_eq!(
                extracted.comments[0].text, "/**/",
                "{lang}: empty /**/ closed immediately"
            );
            assert_eq!(
                extracted.comments[1].text, "// real comment",
                "{lang}: trailing comment preserved"
            );
        }
    }

    #[test]
    fn unterminated_triple_quotes_nested_blocks_and_crlf_continuations() {
        for (lang, src) in [
            ("yaml", "x = '''\n# important comment\n"),
            ("dockerfile", "RUN echo \"\"\"\n# docker comment\n"),
            ("csharp", "var s = \"\"\"\n// csharp comment\n"),
        ] {
            let idx = LineIndex::new(src);
            let extracted = extract_with_fallback(lang, src, &idx);
            assert_eq!(
                extracted.comments.len(),
                1,
                "{lang}: unterminated triple quote must not swallow comment: {:?}",
                extracted.comments
            );
        }

        // TOML literal single quotes do not escape with doubled quotes or backslashes.
        let toml = "win = 'C:\\dir\\' # toml comment\n";
        let toml_idx = LineIndex::new(toml);
        let toml_ext = extract_with_fallback("toml", toml, &toml_idx);
        assert_eq!(
            toml_ext.comments.len(),
            1,
            "toml comment after literal path"
        );

        // Unterminated block comment trims trailing newline so end_line stays accurate.
        let css = "/* unterminated\n";
        let css_idx = LineIndex::new(css);
        let css_ext = extract_with_fallback("css", css, &css_idx);
        assert_eq!(
            css_ext.comments[0].end_line, 0,
            "trailing newline excluded from unterminated block end_line"
        );

        // Nested block comments in Haskell and Lisp.
        let hs = "{- outer {- inner -} still -}\n-- line\n";
        let hs_idx = LineIndex::new(hs);
        let hs_ext = extract_with_fallback("haskell", hs, &hs_idx);
        assert_eq!(hs_ext.comments.len(), 2, "haskell nested block + line");
        assert_eq!(
            hs_ext.comments[0].text, "{- outer {- inner -} still -}",
            "haskell nested block closes at outer delimiter"
        );

        let lisp = "#| outer #| inner |# still |#\n; line\n";
        let l_idx = LineIndex::new(lisp);
        let l_ext = extract_with_fallback("lisp", lisp, &l_idx);
        assert_eq!(l_ext.comments.len(), 2, "lisp nested block + line");
        assert_eq!(
            l_ext.comments[0].text, "#| outer #| inner |# still |#",
            "lisp nested block closes at outer delimiter"
        );

        // CRLF line continuation keeps string intact across lines.
        let crlf_src = "var s = \"a \\\r\nb // fake\"; // real\n";
        let crlf_idx = LineIndex::new(crlf_src);
        let crlf_ext = extract_with_fallback("csharp", crlf_src, &crlf_idx);
        assert_eq!(crlf_ext.comments.len(), 1, "CRLF continuation respected");
        assert_eq!(
            crlf_ext.comments[0].text, "// real",
            "real trailing comment"
        );

        // Banner //// treated as plain // rather than doc comment ///.
        let banner = "//// Section title\n";
        let b_idx = LineIndex::new(banner);
        let b_ext = extract_with_fallback("csharp", banner, &b_idx);
        assert_eq!(
            b_ext.comments[0].kind,
            CommentKind::Line {
                prefix: "//".to_owned()
            },
            "banner //// classified as plain //"
        );
    }

    #[test]
    fn handles_raw_triple_quotes_powershell_terraform_and_clojure() {
        // C# / Kotlin raw triple-quoted string ending with backslash.
        let cs = "var p = \"\"\"C:\\dir\\\"\"\";\nvar note = \"// fake\";\n// real\n";
        let cs_idx = LineIndex::new(cs);
        let cs_out = extract_with_fallback("csharp", cs, &cs_idx);
        assert_eq!(
            cs_out.comments.len(),
            1,
            "only real C# comment: {:?}",
            cs_out.comments
        );
        assert_eq!(cs_out.comments[0].text, "// real", "exact C# comment");

        // PowerShell block comment <# #>, backtick escape in double quotes, doubled single quotes.
        let ps = "<# block\ncomment #>\n$s = \"say `\"hi`\" # not comment\"\n$q = 'it''s # fine'\n# real ps\n";
        let ps_idx = LineIndex::new(ps);
        let ps_out = extract_with_fallback("powershell", ps, &ps_idx);
        assert_eq!(
            ps_out.comments.len(),
            2,
            "ps block + line comment: {:?}",
            ps_out.comments
        );
        assert_eq!(ps_out.comments[1].text, "# real ps", "ps line comment");

        // Terraform/HCL supports #, //, and /* */.
        let tf = "# hash\n// slash\n/* block */\n";
        let tf_idx = LineIndex::new(tf);
        let tf_out = extract_with_fallback("terraform", tf, &tf_idx);
        assert_eq!(tf_out.comments.len(), 3, "terraform supports #, //, /* */");

        // Clojure does not have #| |# block comments.
        let clj = "(def a #|not-block)\n;; real\n";
        let clj_idx = LineIndex::new(clj);
        let clj_out = extract_with_fallback("clojure", clj, &clj_idx);
        assert_eq!(clj_out.comments.len(), 1, "clojure ignores #| |#");
        assert_eq!(clj_out.comments[0].text, ";; real", "clojure line comment");
    }

    #[test]
    fn handles_nested_swift_doc_block_comments() {
        let src = "/** Outer doc /* inner nested */ still outer doc */\nlet x = 1\n// trailing\n";
        let idx = LineIndex::new(src);
        let extracted = extract_with_fallback("swift", src, &idx);
        assert_eq!(
            extracted.comments.len(),
            2,
            "nested /* */ inside /** */ must stay one block comment: {:?}",
            extracted.comments
        );
        assert_eq!(
            extracted.comments[0].text,
            "/** Outer doc /* inner nested */ still outer doc */"
        );
        assert_eq!(extracted.comments[1].text, "// trailing");
    }
}
