//! Quote-aware state-machine fallback lexer for languages without tree-sitter grammars.

use crate::filter::strip_string_quotes_for_language;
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
enum TripleEscape {
    Backslash,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TripleQuoteConfig {
    double: Option<TripleEscape>,
    single: Option<TripleEscape>,
}

impl TripleQuoteConfig {
    const DISABLED: Self = Self {
        double: None,
        single: None,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BacktickMode {
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExtraSyntax {
    None,
    LuaLongBrackets,
    CSharpVerbatim,
    CmakeBrackets,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SingleQuoteBoundary {
    Any,
    NotAfterWordChar,
}

#[derive(Debug, Clone, Copy)]
struct LexerProfile {
    line_markers: &'static [&'static str],
    block_markers: &'static [(&'static str, &'static str)],
    nested_block: NestedBlockMode,
    double_quote: DoubleQuoteMode,
    single_quote: SingleQuoteMode,
    single_quote_boundary: SingleQuoteBoundary,
    backtick_strings: BacktickMode,
    triple_quotes: TripleQuoteConfig,
    hash_boundary: HashBoundary,
    extra: ExtraSyntax,
}

impl LexerProfile {
    const BASE: Self = Self {
        line_markers: &[],
        block_markers: &[],
        nested_block: NestedBlockMode::Disabled,
        double_quote: DoubleQuoteMode::Disabled,
        single_quote: SingleQuoteMode::Disabled,
        single_quote_boundary: SingleQuoteBoundary::Any,
        backtick_strings: BacktickMode::Disabled,
        triple_quotes: TripleQuoteConfig::DISABLED,
        hash_boundary: HashBoundary::Any,
        extra: ExtraSyntax::None,
    };

    const C_STYLE: Self = Self {
        line_markers: &["///", "//!", "//"],
        block_markers: &[("/**", "*/"), ("/*!", "*/"), ("/*", "*/")],
        double_quote: DoubleQuoteMode::Backslash,
        single_quote: SingleQuoteMode::Backslash,
        backtick_strings: BacktickMode::Enabled,
        ..Self::BASE
    };

    fn for_language(language_id: &str) -> Self {
        let mut buf = [0_u8; 32];
        let Some(id) = crate::ts_parser::ascii_lower_stack(language_id, &mut buf) else {
            return Self::C_STYLE;
        };
        if let Some(profile) = Self::markup_or_data_profile(id) {
            return profile;
        }
        Self::code_profile(id)
    }

    fn markup_or_data_profile(id: &str) -> Option<Self> {
        let profile = match id {
            "html" | "xml" | "svg" | "vue" | "svelte" | "markdown" | "md" => Self {
                block_markers: &[("<!--", "-->")],
                ..Self::BASE
            },
            "css" => Self {
                block_markers: &[("/*", "*/")],
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Backslash,
                ..Self::BASE
            },
            "yaml" | "yml" => Self {
                line_markers: &["#"],
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Doubled,
                single_quote_boundary: SingleQuoteBoundary::NotAfterWordChar,
                hash_boundary: HashBoundary::LineStartOrSpace,
                ..Self::BASE
            },
            "toml" => Self {
                line_markers: &["#"],
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Literal,
                triple_quotes: TripleQuoteConfig {
                    double: Some(TripleEscape::Backslash),
                    single: Some(TripleEscape::None),
                },
                hash_boundary: HashBoundary::Any,
                ..Self::BASE
            },
            "ini" | "properties" => Self {
                line_markers: &[";", "#"],
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Backslash,
                hash_boundary: HashBoundary::LineStartOrSpace,
                ..Self::BASE
            },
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
            "python" | "py" => Self {
                line_markers: &["#"],
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Backslash,
                triple_quotes: TripleQuoteConfig {
                    double: Some(TripleEscape::Backslash),
                    single: Some(TripleEscape::Backslash),
                },
                ..Self::BASE
            },
            "shellscript" | "bash" | "sh" | "zsh" => Self {
                line_markers: &["#"],
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Literal,
                backtick_strings: BacktickMode::Enabled,
                hash_boundary: HashBoundary::LineStartOrSpace,
                ..Self::BASE
            },
            "elixir" | "ex" => Self {
                line_markers: &["#"],
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Backslash,
                backtick_strings: BacktickMode::Enabled,
                triple_quotes: TripleQuoteConfig {
                    double: Some(TripleEscape::Backslash),
                    single: Some(TripleEscape::Backslash),
                },
                ..Self::BASE
            },
            "julia" => Self {
                line_markers: &["#"],
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Backslash,
                backtick_strings: BacktickMode::Enabled,
                triple_quotes: TripleQuoteConfig {
                    double: Some(TripleEscape::Backslash),
                    single: None,
                },
                ..Self::BASE
            },
            "powershell" | "ps1" => Self {
                line_markers: &["#"],
                block_markers: &[("<#", "#>")],
                double_quote: DoubleQuoteMode::BacktickEscape,
                single_quote: SingleQuoteMode::Doubled,
                ..Self::BASE
            },
            "terraform" | "hcl" => Self {
                line_markers: &["#", "//"],
                block_markers: &[("/*", "*/")],
                double_quote: DoubleQuoteMode::Backslash,
                ..Self::BASE
            },
            "cmake" => Self {
                line_markers: &["#"],
                double_quote: DoubleQuoteMode::Backslash,
                extra: ExtraSyntax::CmakeBrackets,
                ..Self::BASE
            },
            "makefile" | "dockerfile" => Self {
                line_markers: &["#"],
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Backslash,
                ..Self::BASE
            },
            "ruby" | "rb" | "perl" | "pl" | "r" | "nix" | "graphql" => Self {
                line_markers: &["#"],
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Backslash,
                backtick_strings: BacktickMode::Enabled,
                ..Self::BASE
            },
            "lisp" | "scheme" | "elisp" => Self {
                line_markers: &[";;", ";"],
                block_markers: &[("#|", "|#")],
                nested_block: NestedBlockMode::Enabled,
                double_quote: DoubleQuoteMode::Backslash,
                ..Self::BASE
            },
            "clojure" | "clj" | "asm" | "nasm" => Self {
                line_markers: &[";;", ";"],
                double_quote: DoubleQuoteMode::Backslash,
                ..Self::BASE
            },
            "latex" | "tex" | "matlab" | "erlang" | "prolog" => Self {
                line_markers: &["%%", "%"],
                double_quote: DoubleQuoteMode::Backslash,
                ..Self::BASE
            },
            _ => return None,
        };
        Some(profile)
    }

    fn slash_or_dash_profile(id: &str) -> Self {
        match id {
            "sql" => Self {
                line_markers: &["--"],
                block_markers: &[("/*", "*/")],
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Doubled,
                backtick_strings: BacktickMode::Enabled,
                ..Self::BASE
            },
            "lua" => Self {
                line_markers: &["--"],
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Backslash,
                extra: ExtraSyntax::LuaLongBrackets,
                ..Self::BASE
            },
            "haskell" | "hs" | "elm" => Self {
                line_markers: &["--"],
                block_markers: &[("{-", "-}")],
                nested_block: NestedBlockMode::Enabled,
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Backslash,
                single_quote_boundary: SingleQuoteBoundary::NotAfterWordChar,
                ..Self::BASE
            },
            "php" => Self {
                line_markers: &["//", "#"],
                block_markers: &[("/**", "*/"), ("/*", "*/")],
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Backslash,
                backtick_strings: BacktickMode::Enabled,
                ..Self::BASE
            },
            "csharp" | "cs" => Self {
                line_markers: &["///", "//!", "//"],
                block_markers: &[("/**", "*/"), ("/*!", "*/"), ("/*", "*/")],
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Backslash,
                triple_quotes: TripleQuoteConfig {
                    double: Some(TripleEscape::None),
                    single: None,
                },
                extra: ExtraSyntax::CSharpVerbatim,
                ..Self::BASE
            },
            "kotlin" | "kt" | "scala" => Self {
                line_markers: &["///", "//!", "//"],
                block_markers: &[("/**", "*/"), ("/*!", "*/"), ("/*", "*/")],
                nested_block: NestedBlockMode::Enabled,
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Backslash,
                triple_quotes: TripleQuoteConfig {
                    double: Some(TripleEscape::None),
                    single: None,
                },
                ..Self::BASE
            },
            "swift" => Self {
                line_markers: &["///", "//!", "//"],
                block_markers: &[("/**", "*/"), ("/*!", "*/"), ("/*", "*/")],
                nested_block: NestedBlockMode::Enabled,
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Backslash,
                triple_quotes: TripleQuoteConfig {
                    double: Some(TripleEscape::Backslash),
                    single: None,
                },
                ..Self::BASE
            },
            "dart" | "groovy" => Self {
                line_markers: &["///", "//!", "//"],
                block_markers: &[("/**", "*/"), ("/*!", "*/"), ("/*", "*/")],
                double_quote: DoubleQuoteMode::Backslash,
                single_quote: SingleQuoteMode::Backslash,
                triple_quotes: TripleQuoteConfig {
                    double: Some(TripleEscape::Backslash),
                    single: Some(TripleEscape::Backslash),
                },
                ..Self::BASE
            },
            // C-style default (scss, less, jsonc, etc.)
            _ => Self::C_STYLE,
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
            push_string(&mut strings, pos..end, text, language_id, line_index);
            pos = end;
            continue;
        }

        // 2. C# verbatim strings (@"...", $@"...", @$"...", "" escape, no backslash escape, multiline).
        if profile.extra == ExtraSyntax::CSharpVerbatim
            && let Some(quote_offset) = match_csharp_verbatim_open(bytes, pos)
            && let Some(end) = scan_delimited_string(
                bytes,
                pos + quote_offset,
                b'"',
                EscapeStyle::Doubled,
                NewlineBehavior::AllowMultiline,
            )
        {
            push_string(&mut strings, pos..end, text, language_id, line_index);
            pos = end;
            continue;
        }

        // 3. Quoted strings (must win over comment markers so "https://..." stays a string).
        if let Some(end) = try_scan_string(bytes, pos, &profile) {
            push_string(&mut strings, pos..end, text, language_id, line_index);
            pos = end;
            continue;
        }

        // 4-6. Language-specific bracket/long-bracket syntax.
        if let Some(next_pos) = try_scan_extra_syntax(
            text,
            pos,
            language_id,
            &profile,
            &mut comments,
            &mut strings,
            line_index,
        ) {
            pos = next_pos;
            continue;
        }

        // 7. Block comments (checked before line comments so Lua `--[[` beats `--`).
        if let Some((open, close)) = match_block_open(text, pos, profile.block_markers) {
            let end = scan_block_comment_end(text, pos, open, close, profile.nested_block);
            push_block_comment(&mut comments, pos, end, open, close, text, line_index);
            pos = end;
            continue;
        }

        // 8. Line comments.
        if let Some(marker) = match_line_marker(text, pos, &profile) {
            let mut end = pos + marker.len();
            while end < len && !matches!(bytes[end], b'\n' | b'\r') {
                end += 1;
            }
            let raw = &text[pos..end];
            let line = line_index.offset_to_position(pos).line;
            comments.push(RawComment {
                byte_range: pos..end,
                start_line: line,
                end_line: line,
                kind: CommentKind::Line {
                    prefix: marker.to_owned(),
                },
                text: raw.to_owned(),
            });
            pos = if bytes.get(end..end + 2) == Some(b"\r\n") {
                end + 2
            } else if end < len {
                end + 1
            } else {
                end
            };
            continue;
        }

        pos = next_char_boundary(text, pos);
    }

    ExtractedSpans { comments, strings }
}

fn match_csharp_verbatim_open(bytes: &[u8], pos: usize) -> Option<usize> {
    if bytes.get(pos..pos + 2) == Some(b"@\"") {
        Some(1)
    } else if matches!(bytes.get(pos..pos + 3), Some(b"$@\"" | b"@$\"")) {
        Some(2)
    } else {
        None
    }
}

fn try_scan_extra_syntax(
    text: &str,
    pos: usize,
    language_id: &str,
    profile: &LexerProfile,
    comments: &mut Vec<RawComment>,
    strings: &mut Vec<StringSpan>,
    line_index: &LineIndex,
) -> Option<usize> {
    let len = text.len();
    match profile.extra {
        ExtraSyntax::LuaLongBrackets => {
            if let Some((open_len, eq_count)) = match_long_bracket(text, pos) {
                let end = scan_long_bracket_end(text, pos + open_len, eq_count).unwrap_or(len);
                push_string(strings, pos..end, text, language_id, line_index);
                return Some(end);
            }
            if text[pos..].starts_with("--")
                && let Some((open_len, eq_count)) = match_long_bracket(text, pos + 2)
            {
                let full_open_len = 2 + open_len;
                let end = scan_long_bracket_end(text, pos + full_open_len, eq_count).unwrap_or(len);
                let close = format_long_bracket_close(eq_count);
                push_block_comment(
                    comments,
                    pos,
                    end,
                    &text[pos..pos + full_open_len],
                    &close,
                    text,
                    line_index,
                );
                return Some(end);
            }
            None
        }
        ExtraSyntax::CmakeBrackets
            if text.as_bytes()[pos] == b'#'
                && let Some((open_len, eq_count)) = match_long_bracket(text, pos + 1) =>
        {
            let full_open_len = 1 + open_len;
            let end = scan_long_bracket_end(text, pos + full_open_len, eq_count).unwrap_or(len);
            let close = format_long_bracket_close(eq_count);
            push_block_comment(
                comments,
                pos,
                end,
                &text[pos..pos + full_open_len],
                &close,
                text,
                line_index,
            );
            Some(end)
        }
        ExtraSyntax::CSharpVerbatim | ExtraSyntax::CmakeBrackets | ExtraSyntax::None => None,
    }
}

fn push_block_comment(
    comments: &mut Vec<RawComment>,
    start: usize,
    end: usize,
    open: &str,
    close: &str,
    text: &str,
    line_index: &LineIndex,
) {
    let raw = text[start..end].trim_end_matches(['\r', '\n']);
    if raw.is_empty() {
        return;
    }
    let trimmed_end = start + raw.len();
    comments.push(RawComment {
        byte_range: start..trimmed_end,
        start_line: line_index.offset_to_position(start).line,
        end_line: line_index.offset_to_position(trimmed_end).line,
        kind: CommentKind::Block {
            open: open.to_owned(),
            close: close.to_owned(),
        },
        text: raw.to_owned(),
    });
}

fn match_long_bracket(text: &str, pos: usize) -> Option<(usize, usize)> {
    let rest = text[pos..].strip_prefix('[')?;
    let eq_count = rest.bytes().take_while(|&b| b == b'=').count();
    rest.as_bytes()
        .get(eq_count)
        .filter(|&&b| b == b'[')
        .map(|_| (1 + eq_count + 1, eq_count))
}

fn scan_long_bracket_end(text: &str, content_start: usize, eq_count: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut pos = content_start;
    while let Some(rel) = text[pos..].find(']') {
        let after_bracket = pos + rel + 1;
        let matched_eq = bytes
            .get(after_bracket..after_bracket + eq_count)
            .is_some_and(|slice| slice.iter().all(|&b| b == b'='));
        if matched_eq && bytes.get(after_bracket + eq_count) == Some(&b']') {
            return Some(after_bracket + eq_count + 1);
        }
        pos = after_bracket;
    }
    None
}

fn format_long_bracket_close(eq_count: usize) -> String {
    let mut close = String::with_capacity(eq_count + 2);
    close.push(']');
    for _ in 0..eq_count {
        close.push('=');
    }
    close.push(']');
    close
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

fn scan_triple_quote(text: &str, start: usize, delim: &str, escape: TripleEscape) -> Option<usize> {
    if !text[start..].starts_with(delim) {
        return None;
    }
    let body_start = start + delim.len();
    let bytes = text.as_bytes();
    let quote_byte = delim.as_bytes()[0];
    let mut pos = body_start;
    while pos < bytes.len() {
        if escape == TripleEscape::Backslash && bytes[pos] == b'\\' && pos + 1 < bytes.len() {
            pos = if bytes.get(pos + 1..pos + 3) == Some(b"\r\n") {
                pos + 3
            } else {
                next_char_boundary(text, pos + 1)
            };
            continue;
        }
        if text[pos..].starts_with(delim) {
            let mut end = pos + delim.len();
            let mut extra = 0_usize;
            while extra < 2 && bytes.get(end) == Some(&quote_byte) {
                end += 1;
                extra += 1;
            }
            return Some(end);
        }
        pos = next_char_boundary(text, pos);
    }
    None
}

fn try_scan_string(bytes: &[u8], pos: usize, profile: &LexerProfile) -> Option<usize> {
    let ch = bytes[pos];
    if ch == b'"' {
        let escape = match profile.double_quote {
            DoubleQuoteMode::BacktickEscape => EscapeStyle::Backtick,
            DoubleQuoteMode::Backslash => EscapeStyle::Backslash,
            DoubleQuoteMode::Disabled => return None,
        };
        return scan_delimited_string(
            bytes,
            pos,
            b'"',
            escape,
            NewlineBehavior::TerminateOnNewline,
        );
    }
    if ch == b'\'' {
        if profile.single_quote_boundary == SingleQuoteBoundary::NotAfterWordChar
            && pos > 0
            && (bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_')
        {
            return None;
        }
        let escape = match profile.single_quote {
            SingleQuoteMode::Doubled => EscapeStyle::Doubled,
            SingleQuoteMode::Literal => EscapeStyle::None,
            SingleQuoteMode::Backslash => EscapeStyle::Backslash,
            SingleQuoteMode::Disabled => return None,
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
    language_id: &str,
    line_index: &LineIndex,
) {
    if let Some(raw) = text.get(byte_range.start..byte_range.end) {
        strings.push(StringSpan {
            range: line_index.byte_range_to_range(byte_range.start..byte_range.end),
            content: strip_string_quotes_for_language(raw, language_id).to_owned(),
            raw_text: raw.to_owned(),
            byte_range,
        });
    }
}

fn next_char_boundary(text: &str, pos: usize) -> usize {
    text[pos..]
        .chars()
        .next()
        .map_or(text.len(), |ch| pos + ch.len_utf8())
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
            extracted.comments[0].text, "/** Outer doc /* inner nested */ still outer doc */",
            "full nested swift doc comment kept"
        );
        assert_eq!(extracted.comments[1].text, "// trailing", "trailing line");
    }

    #[test]
    fn handles_toml_no_space_hash_triple_four_quote_and_standalone_cr() {
        let toml = "port = 8080#comment\n";
        let t_idx = LineIndex::new(toml);
        let t = extract_with_fallback("toml", toml, &t_idx);
        assert_eq!(t.comments.len(), 1, "toml inline hash without space");
        assert_eq!(t.comments[0].text, "#comment", "exact toml comment text");

        let four_quote = "s = \"\"\"hello\"\"\"\"\n# real after four quotes\n";
        let fq_idx = LineIndex::new(four_quote);
        let fq = extract_with_fallback("python", four_quote, &fq_idx);
        assert_eq!(
            fq.comments.len(),
            1,
            "4-quote closing run must not swallow next line comment: {:?}",
            fq.comments
        );
        assert_eq!(
            fq.comments[0].text, "# real after four quotes",
            "comment after 4-quote closing preserved"
        );

        let cr = "# first\r# second\r\n# third";
        let cr_idx = LineIndex::new(cr);
        let cr_ext = extract_with_fallback("python", cr, &cr_idx);
        assert_eq!(cr_ext.comments.len(), 3, "CR/CRLF/EOF comments extracted");
        assert_eq!(cr_ext.comments[0].text, "# first", "CR line 0");
        assert_eq!(cr_ext.comments[1].text, "# second", "CRLF line 1");
        assert_eq!(cr_ext.comments[2].text, "# third", "EOF without newline");
        assert_eq!(cr_ext.comments[0].start_line, 0, "line 0 index");
        assert_eq!(cr_ext.comments[1].start_line, 1, "line 1 index");
        assert_eq!(cr_ext.comments[2].start_line, 2, "line 2 index");
    }

    #[test]
    fn handles_lua_long_brackets_kotlin_scala_nested_and_csharp_verbatim() {
        let lua = "local s = [=[ -- not comment ]=]\nlocal t = [[ also ] not end ]]\n--[=[ leveled\nblock ]=] -- tail\n";
        let l_idx = LineIndex::new(lua);
        let l_ext = extract_with_fallback("lua", lua, &l_idx);
        assert_eq!(l_ext.strings.len(), 2, "both lua long-bracket strings");
        assert_eq!(
            l_ext.comments.len(),
            2,
            "leveled block + trailing line comment: {:?}",
            l_ext.comments
        );
        assert_eq!(
            l_ext.comments[0].kind,
            CommentKind::Block {
                open: "--[=[".to_owned(),
                close: "]=]".to_owned(),
            },
            "leveled lua block delimiters preserved"
        );
        assert_eq!(l_ext.comments[1].text, "-- tail", "trailing lua comment");

        for lang in ["kotlin", "scala"] {
            let src = "/* outer /* inner */ still outer */\n// trailing\n";
            let idx = LineIndex::new(src);
            let ext = extract_with_fallback(lang, src, &idx);
            assert_eq!(
                ext.comments.len(),
                2,
                "{lang}: nested block comment + line comment: {:?}",
                ext.comments
            );
            assert_eq!(
                ext.comments[0].text, "/* outer /* inner */ still outer */",
                "{lang}: nested block kept intact"
            );
        }

        let cs = "var p = @\"C:\\dir\\\"; // real after verbatim\nvar q = @\"say \"\"hi\"\" // fake\";\n";
        let cs_idx = LineIndex::new(cs);
        let cs_ext = extract_with_fallback("csharp", cs, &cs_idx);
        assert_eq!(
            cs_ext.comments.len(),
            1,
            "C# verbatim string must close before comment: {:?}",
            cs_ext.comments
        );
        assert_eq!(
            cs_ext.comments[0].text, "// real after verbatim",
            "comment after C# verbatim string extracted"
        );
    }

    #[test]
    fn handles_python_bash_profiles_cmake_brackets_and_unclosed_block() {
        let py = "# py comment\n";
        let py_ext = extract_with_fallback("python", py, &LineIndex::new(py));
        assert_eq!(
            py_ext.comments[0].kind,
            CommentKind::Line {
                prefix: "#".to_owned()
            },
            "python fallback uses # not //"
        );

        let sh = "echo ${#arr} # sh comment\n";
        let sh_ext = extract_with_fallback("bash", sh, &LineIndex::new(sh));
        assert_eq!(sh_ext.comments.len(), 1, "bash ${{#arr}} is not a comment");
        assert_eq!(sh_ext.comments[0].text, "# sh comment", "bash comment");

        let cmake = "#[[ bracket\ncomment ]]\nmessage(don't break `here)\n# real cmake\n";
        let c_idx = LineIndex::new(cmake);
        let c_ext = extract_with_fallback("cmake", cmake, &c_idx);
        assert_eq!(
            c_ext.comments.len(),
            2,
            "cmake bracket comment and line comment after apostrophe/backtick: {:?}",
            c_ext.comments
        );
        assert_eq!(
            c_ext.comments[0].kind,
            CommentKind::Block {
                open: "#[[".to_owned(),
                close: "]]".to_owned(),
            },
            "cmake bracket comment delimiter"
        );
        assert_eq!(c_ext.comments[1].text, "# real cmake", "cmake line comment");

        let unclosed = "/* unclosed without newline";
        let u_ext = extract_with_fallback("css", unclosed, &LineIndex::new(unclosed));
        assert_eq!(u_ext.comments.len(), 1, "unclosed block comment emitted");
        assert_eq!(u_ext.comments[0].text, unclosed, "unclosed text intact");
    }

    #[test]
    fn handles_csharp_interpolated_verbatim_and_yaml_apostrophes() {
        let cs = "var a = @$\"C:\\dir\\\"; // after at-dollar\nvar b = $@\"line1\n// not a comment\nline2\"; // real\n";
        let cs_ext = extract_with_fallback("csharp", cs, &LineIndex::new(cs));
        assert_eq!(
            cs_ext.comments.len(),
            2,
            "expected two real comments around @$/$@ verbatim strings: {:?}",
            cs_ext.comments
        );
        assert_eq!(cs_ext.comments[0].text, "// after at-dollar");
        assert_eq!(cs_ext.comments[1].text, "// real");
        assert_eq!(cs_ext.strings[0].raw_text, "@$\"C:\\dir\\\"");
        assert!(cs_ext.strings[1].raw_text.starts_with("$@\"line1"));

        let yaml = "note: don't # comment isn't lost\n";
        let yaml_ext = extract_with_fallback("yaml", yaml, &LineIndex::new(yaml));
        assert_eq!(
            yaml_ext.comments.len(),
            1,
            "YAML apostrophes must not swallow comment"
        );
        assert_eq!(yaml_ext.comments[0].text, "# comment isn't lost");
    }
}
