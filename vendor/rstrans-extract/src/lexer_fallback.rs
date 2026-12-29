//! Quote-aware state-machine fallback lexer for languages without tree-sitter grammars.

use crate::line_index::LineIndex;
use crate::merge::{
    CommentKind, RawComment, StringSpan, format_long_bracket_close, match_long_bracket_open,
};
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
    Prefix(u8),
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

    const C_STYLE_NO_BACKTICK: Self = Self {
        backtick_strings: BacktickMode::Disabled,
        ..Self::C_STYLE
    };

    fn for_language(language_id: &str) -> Self {
        let mut buf = [0_u8; 32];
        let Some(id) = crate::ascii_lower_stack(language_id, &mut buf) else {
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
        if let Some(profile) = Self::hash_semicolon_percent_profile(id) {
            return profile;
        }
        Self::slash_or_dash_profile(id)
    }

    fn hash_semicolon_percent_profile(id: &str) -> Option<Self> {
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
                single_quote: SingleQuoteMode::Literal,
                single_quote_boundary: SingleQuoteBoundary::NotAfterWordChar,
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
                triple_quotes: TripleQuoteConfig {
                    double: Some(TripleEscape::None),
                    single: None,
                },
                extra: ExtraSyntax::CSharpVerbatim,
                ..Self::C_STYLE_NO_BACKTICK
            },
            "kotlin" | "kt" | "scala" => Self {
                nested_block: NestedBlockMode::Enabled,
                triple_quotes: TripleQuoteConfig {
                    double: Some(TripleEscape::None),
                    single: None,
                },
                ..Self::C_STYLE_NO_BACKTICK
            },
            "swift" => Self {
                nested_block: NestedBlockMode::Enabled,
                triple_quotes: TripleQuoteConfig {
                    double: Some(TripleEscape::Backslash),
                    single: None,
                },
                ..Self::C_STYLE_NO_BACKTICK
            },
            "dart" | "groovy" => Self {
                triple_quotes: TripleQuoteConfig {
                    double: Some(TripleEscape::Backslash),
                    single: Some(TripleEscape::Backslash),
                },
                ..Self::C_STYLE_NO_BACKTICK
            },
            // C-style default (scss, less, jsonc, etc.)
            _ => Self::C_STYLE,
        }
    }
}

/// Extract comments and string literals using a quote-aware fallback state machine.
pub(crate) fn extract_with_fallback(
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
        if let Some(end) = try_scan_string(text, pos, &profile) {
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

        // 5. Block comments (checked before line comments).
        if let Some((open, close)) = match_block_open(text, pos, profile.block_markers) {
            let end = scan_block_comment_end(text, pos, open, close, profile.nested_block);
            push_block_comment(&mut comments, pos, end, open, close, text, line_index);
            pos = end;
            continue;
        }

        // 6. Line comments.
        if let Some(marker) = match_line_marker(text, pos, &profile) {
            let mut end = pos + marker.len();
            while end < len && !matches!(bytes[end], b'\n' | b'\r') {
                end += 1;
            }
            let line = line_index.offset_to_position(pos).line;
            comments.push(RawComment {
                byte_range: pos..end,
                start_line: line,
                end_line: line,
                kind: CommentKind::Line {
                    prefix: marker.to_owned(),
                },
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
            if let Some((open_len, eq_count)) = match_long_bracket_open(&text[pos..]) {
                let end = scan_long_bracket_end(text, pos + open_len, eq_count).unwrap_or(len);
                push_string(strings, pos..end, text, language_id, line_index);
                return Some(end);
            }
            if let Some(rest) = text[pos..].strip_prefix("--")
                && let Some((open_len, eq_count)) = match_long_bracket_open(rest)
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
        ExtraSyntax::CmakeBrackets => {
            if let Some(rest) = text[pos..].strip_prefix('#')
                && let Some((open_len, eq_count)) = match_long_bracket_open(rest)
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
                return Some(end);
            }
            if (pos == 0
                || matches!(
                    text.as_bytes()[pos - 1],
                    b' ' | b'\t' | b'\n' | b'\r' | b'('
                ))
                && let Some((open_len, eq_count)) = match_long_bracket_open(&text[pos..])
                && let Some(end) = scan_long_bracket_end(text, pos + open_len, eq_count)
            {
                push_string(strings, pos..end, text, language_id, line_index);
                return Some(end);
            }
            None
        }
        ExtraSyntax::CSharpVerbatim | ExtraSyntax::None => None,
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
    });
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

fn try_scan_string(text: &str, pos: usize, profile: &LexerProfile) -> Option<usize> {
    let bytes = text.as_bytes();
    let ch = bytes[pos];
    if ch == b'"' {
        let escape = match profile.double_quote {
            DoubleQuoteMode::BacktickEscape => EscapeStyle::Prefix(b'`'),
            DoubleQuoteMode::Backslash => EscapeStyle::Prefix(b'\\'),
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
            && text[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '\''))
        {
            return None;
        }
        let escape = match profile.single_quote {
            SingleQuoteMode::Doubled => EscapeStyle::Doubled,
            SingleQuoteMode::Literal => EscapeStyle::None,
            SingleQuoteMode::Backslash => EscapeStyle::Prefix(b'\\'),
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
            EscapeStyle::Prefix(b'\\'),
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
            EscapeStyle::Prefix(esc) if b == esc => {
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
            // Avoid matching empty `/**/` or banner `/***` as `open = "/**"`.
            if open == "/**" && (rest.starts_with("/**/") || rest.starts_with("/***")) {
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
                let valid = pos == 0
                    || (pos == '\u{FEFF}'.len_utf8() && text.starts_with('\u{FEFF}'))
                    || matches!(text.as_bytes()[pos - 1], b' ' | b'\t' | b'\n' | b'\r');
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
    if let Some(span) = StringSpan::from_byte_range(byte_range, text, language_id, line_index) {
        strings.push(span);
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

    fn raw_text<'a>(src: &'a str, comment: &RawComment) -> &'a str {
        &src[comment.byte_range.clone()]
    }

    #[test]
    fn handles_csharp_jsonc_and_strings_with_comment_markers() {
        let src = "// C# comment\nvar url = \"https://example.com /* not comment */\";\n/* real block */\n";
        let idx = LineIndex::new(src);
        let cs = extract_with_fallback("csharp", src, &idx);
        assert_eq!(cs.comments.len(), 2, "only 2 real C# comments");
        assert!(
            cs.comments
                .iter()
                .all(|c| !raw_text(src, c).contains("example.com")),
            "URL string ignored"
        );

        let jsonc = "{\n  \"endpoint\": \"https://api.example.com\", // real comment\n  \"note\": \"// fake\"\n}\n";
        let j_idx = LineIndex::new(jsonc);
        let j = extract_with_fallback("jsonc", jsonc, &j_idx);
        assert_eq!(j.comments.len(), 1, "only trailing jsonc comment");
        assert_eq!(
            raw_text(jsonc, &j.comments[0]),
            "// real comment",
            "exact comment text"
        );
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
            raw_text(src, &extracted.comments[0]),
            "-- real sql comment",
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
        assert_eq!(
            raw_text(src, &extracted.comments[1]),
            "-- single",
            "lua line comment"
        );
    }

    #[test]
    fn handles_yaml_toml_and_html() {
        let yaml = "color: \"#ff00aa\"\nurl: https://example.com#frag\nname: '#not-comment' # real yaml comment\n";
        let y_idx = LineIndex::new(yaml);
        let y = extract_with_fallback("yaml", yaml, &y_idx);
        assert_eq!(y.comments.len(), 1, "only real yaml comment");
        assert_eq!(
            raw_text(yaml, &y.comments[0]),
            "# real yaml comment",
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
            raw_text(html, &h.comments[0]),
            "<!-- real html comment -->",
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
            raw_text(yaml_apos, &apos_extracted.comments[0]),
            "# apostrophe yaml comment",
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
                raw_text(src, &extracted.comments[0]),
                "/**/",
                "{lang}: empty /**/ closed immediately"
            );
            assert_eq!(
                raw_text(src, &extracted.comments[1]),
                "// real comment",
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
            raw_text(hs, &hs_ext.comments[0]),
            "{- outer {- inner -} still -}",
            "haskell nested block closes at outer delimiter"
        );

        let lisp = "#| outer #| inner |# still |#\n; line\n";
        let l_idx = LineIndex::new(lisp);
        let l_ext = extract_with_fallback("lisp", lisp, &l_idx);
        assert_eq!(l_ext.comments.len(), 2, "lisp nested block + line");
        assert_eq!(
            raw_text(lisp, &l_ext.comments[0]),
            "#| outer #| inner |# still |#",
            "lisp nested block closes at outer delimiter"
        );

        // CRLF line continuation keeps string intact across lines.
        let crlf_src = "var s = \"a \\\r\nb // fake\"; // real\n";
        let crlf_idx = LineIndex::new(crlf_src);
        let crlf_ext = extract_with_fallback("csharp", crlf_src, &crlf_idx);
        assert_eq!(crlf_ext.comments.len(), 1, "CRLF continuation respected");
        assert_eq!(
            raw_text(crlf_src, &crlf_ext.comments[0]),
            "// real",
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
        assert_eq!(
            raw_text(cs, &cs_out.comments[0]),
            "// real",
            "exact C# comment"
        );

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
        assert_eq!(
            raw_text(ps, &ps_out.comments[1]),
            "# real ps",
            "ps line comment"
        );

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
        assert_eq!(
            raw_text(clj, &clj_out.comments[0]),
            ";; real",
            "clojure line comment"
        );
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
            raw_text(src, &extracted.comments[0]),
            "/** Outer doc /* inner nested */ still outer doc */",
            "full nested swift doc comment kept"
        );
        assert_eq!(
            raw_text(src, &extracted.comments[1]),
            "// trailing",
            "trailing line"
        );
    }

    #[test]
    fn handles_toml_no_space_hash_triple_four_quote_and_standalone_cr() {
        let toml = "port = 8080#comment\n";
        let t_idx = LineIndex::new(toml);
        let t = extract_with_fallback("toml", toml, &t_idx);
        assert_eq!(t.comments.len(), 1, "toml inline hash without space");
        assert_eq!(
            raw_text(toml, &t.comments[0]),
            "#comment",
            "exact toml comment text"
        );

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
            raw_text(four_quote, &fq.comments[0]),
            "# real after four quotes",
            "comment after 4-quote closing preserved"
        );

        let cr = "# first\r# second\r\n# third";
        let cr_idx = LineIndex::new(cr);
        let cr_ext = extract_with_fallback("python", cr, &cr_idx);
        assert_eq!(cr_ext.comments.len(), 3, "CR/CRLF/EOF comments extracted");
        assert_eq!(raw_text(cr, &cr_ext.comments[0]), "# first", "CR line 0");
        assert_eq!(raw_text(cr, &cr_ext.comments[1]), "# second", "CRLF line 1");
        assert_eq!(
            raw_text(cr, &cr_ext.comments[2]),
            "# third",
            "EOF without newline"
        );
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
            l_ext.strings[0].content, " -- not comment ",
            "lua leveled long brackets stripped"
        );
        assert_eq!(
            l_ext.strings[1].content, " also ] not end ",
            "lua double brackets stripped"
        );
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
        assert_eq!(
            raw_text(lua, &l_ext.comments[1]),
            "-- tail",
            "trailing lua comment"
        );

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
                raw_text(src, &ext.comments[0]),
                "/* outer /* inner */ still outer */",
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
            raw_text(cs, &cs_ext.comments[0]),
            "// real after verbatim",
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
        assert_eq!(
            raw_text(sh, &sh_ext.comments[0]),
            "# sh comment",
            "bash comment"
        );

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
        assert_eq!(
            raw_text(cmake, &c_ext.comments[1]),
            "# real cmake",
            "cmake line comment"
        );

        let unclosed = "/* unclosed without newline";
        let u_ext = extract_with_fallback("css", unclosed, &LineIndex::new(unclosed));
        assert_eq!(u_ext.comments.len(), 1, "unclosed block comment emitted");
        assert_eq!(
            raw_text(unclosed, &u_ext.comments[0]),
            unclosed,
            "unclosed text intact"
        );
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
        assert_eq!(raw_text(cs, &cs_ext.comments[0]), "// after at-dollar");
        assert_eq!(raw_text(cs, &cs_ext.comments[1]), "// real");
        assert_eq!(cs_ext.strings[0].content, "C:\\dir\\");
        assert!(cs_ext.strings[1].content.starts_with("line1"));

        let yaml = "note: don't # comment isn't lost\n";
        let yaml_ext = extract_with_fallback("yaml", yaml, &LineIndex::new(yaml));
        assert_eq!(
            yaml_ext.comments.len(),
            1,
            "YAML apostrophes must not swallow comment"
        );
        assert_eq!(
            raw_text(yaml, &yaml_ext.comments[0]),
            "# comment isn't lost"
        );
    }

    #[test]
    fn handles_bom_line0_hash_comment_and_haskell_multi_prime() {
        let bom_yaml = "\u{FEFF}# header comment\nkey: value\n";
        let y_ext = extract_with_fallback("yaml", bom_yaml, &LineIndex::new(bom_yaml));
        assert_eq!(y_ext.comments.len(), 1, "BOM line-0 hash comment extracted");
        assert_eq!(raw_text(bom_yaml, &y_ext.comments[0]), "# header comment");

        let hs = "let x'' = ' ' -- comment 'z'\n";
        let h_ext = extract_with_fallback("haskell", hs, &LineIndex::new(hs));
        assert_eq!(
            h_ext.comments.len(),
            1,
            "multi-prime identifier must not swallow comment"
        );
        assert_eq!(raw_text(hs, &h_ext.comments[0]), "-- comment 'z'");

        let banner = "/*** banner\n * body\n */\n";
        let b_ext = extract_with_fallback("kotlin", banner, &LineIndex::new(banner));
        assert_eq!(
            b_ext.comments[0].kind,
            CommentKind::Block {
                open: "/*".to_owned(),
                close: "*/".to_owned(),
            },
            "/*** banner classified as plain /* matching merge.rs"
        );
    }

    #[test]
    fn handles_makefile_and_dockerfile_literal_single_quotes_and_apostrophes() {
        let dockerfile = concat!(
            "RUN echo 'C:\\' # don't remove\n",
            "RUN echo it's ready # keep this\n",
            "RUN echo '# not a comment' # real comment\n",
        );
        let d_ext = extract_with_fallback("dockerfile", dockerfile, &LineIndex::new(dockerfile));
        let d_comments: Vec<&str> = d_ext
            .comments
            .iter()
            .map(|c| raw_text(dockerfile, c))
            .collect();
        assert_eq!(
            d_comments,
            vec!["# don't remove", "# keep this", "# real comment"],
            "Dockerfile literal single quotes and apostrophes must preserve comments"
        );

        let makefile = concat!(
            "all:\n",
            "\tprintf 'dir\\' # don't change\n",
            "\t$(info it's ready) # don't fail\n",
            "\techo '# inside' # outside\n",
        );
        let m_ext = extract_with_fallback("makefile", makefile, &LineIndex::new(makefile));
        let m_comments: Vec<&str> = m_ext
            .comments
            .iter()
            .map(|c| raw_text(makefile, c))
            .collect();
        assert_eq!(
            m_comments,
            vec!["# don't change", "# don't fail", "# outside"],
            "Makefile literal single quotes and apostrophes must preserve comments"
        );
    }

    #[test]
    fn handles_unicode_apostrophes_in_yaml_and_haskell() {
        let yaml = "note: café's menu # don't edit\n";
        let y_ext = extract_with_fallback("yaml", yaml, &LineIndex::new(yaml));
        assert_eq!(
            y_ext.comments.len(),
            1,
            "non-ASCII word apostrophe must not swallow YAML comment: {:?}",
            y_ext.comments
        );
        assert_eq!(raw_text(yaml, &y_ext.comments[0]), "# don't edit");

        let hs = "let α' = 'a' -- don't drop\n";
        let h_ext = extract_with_fallback("haskell", hs, &LineIndex::new(hs));
        assert_eq!(
            h_ext.comments.len(),
            1,
            "non-ASCII prime identifier must not swallow Haskell comment: {:?}",
            h_ext.comments
        );
        assert_eq!(raw_text(hs, &h_ext.comments[0]), "-- don't drop");
    }

    #[test]
    fn handles_cmake_raw_bracket_arguments_without_false_comments() {
        let cmake = concat!(
            "set(SCRIPT [=[ \n # embedded script comment \n ]=])\n",
            "message([[ # not a comment ]])\n",
            "#[=[ leveled bracket comment ]=]\n",
            "# real cmake comment\n",
        );
        let c_ext = extract_with_fallback("cmake", cmake, &LineIndex::new(cmake));
        let comments: Vec<&str> = c_ext.comments.iter().map(|c| raw_text(cmake, c)).collect();
        assert_eq!(
            comments,
            vec!["#[=[ leveled bracket comment ]=]", "# real cmake comment"],
            "CMake bracket arguments must not emit embedded '#' lines as comments"
        );
        assert_eq!(
            c_ext.comments[0].kind,
            CommentKind::Block {
                open: "#[=[".to_owned(),
                close: "]=]".to_owned(),
            },
            "leveled CMake bracket comment delimiter preserved"
        );
        assert_eq!(
            c_ext.strings.len(),
            2,
            "both CMake raw bracket arguments extracted as strings"
        );
        assert!(
            c_ext.strings[0]
                .content
                .contains("# embedded script comment"),
            "leveled bracket argument quotes stripped cleanly: {:?}",
            c_ext.strings[0]
        );
        assert_eq!(
            c_ext.strings[1].content, " # not a comment ",
            "double-bracket argument quotes stripped cleanly"
        );
    }

    #[test]
    fn covers_all_markup_and_data_profiles_and_aliases() {
        // HTML-family aliases: only <!-- -->, unclosed quotes and apostrophes never swallow comments.
        let markup = "<div data-x=\"unclosed>It's fine<!-- keep me --></div>\n";
        for lang in ["html", "xml", "svg", "vue", "svelte", "markdown", "md"] {
            let ext = extract_with_fallback(lang, markup, &LineIndex::new(markup));
            assert_eq!(
                ext.comments.len(),
                1,
                "{lang}: expected single HTML block comment: {:?}",
                ext.comments
            );
            assert_eq!(
                raw_text(markup, &ext.comments[0]),
                "<!-- keep me -->",
                "{lang}: exact block comment"
            );
            assert_eq!(
                ext.strings,
                Vec::<StringSpan>::new(),
                "{lang}: markup profile does not scan strings"
            );
        }

        // CSS: /* */ ignored inside double and single strings.
        let css = "a { content: \"/* fake */\"; font-family: '/* fake2 */'; } /* real css */\n";
        let css_ext = extract_with_fallback("css", css, &LineIndex::new(css));
        assert_eq!(css_ext.comments.len(), 1, "only real css comment");
        assert_eq!(raw_text(css, &css_ext.comments[0]), "/* real css */");
        assert_eq!(css_ext.strings.len(), 2, "both css strings extracted");

        // YAML alias `yml` with tab-preceded # and doubled single-quote escape.
        let yml = "k: 'it''s # inside'\t# after tab\nid: foo#bar\n";
        let yml_ext = extract_with_fallback("yml", yml, &LineIndex::new(yml));
        assert_eq!(yml_ext.comments.len(), 1, "only tab-preceded # comment");
        assert_eq!(raw_text(yml, &yml_ext.comments[0]), "# after tab");

        // TOML literal triple-single with trailing backslash and 5-quote closing run.
        let toml = concat!(
            "p = '''C:\\dir\\''' # after literal triple single\n",
            "q = \"\"\"hello\"\"\"\"\" # after five quotes\n",
        );
        let t_ext = extract_with_fallback("toml", toml, &LineIndex::new(toml));
        let t_comments: Vec<&str> = t_ext.comments.iter().map(|c| raw_text(toml, c)).collect();
        assert_eq!(
            t_comments,
            vec!["# after literal triple single", "# after five quotes"],
            "TOML triple-single literal and 5-quote closing preserved"
        );

        // INI and properties: `;` anywhere, `#` only at start/BOM/space/tab.
        let ini =
            "\u{FEFF}# bom hash\nkey=val#notcomment ; inline semi\nkey2=\"a;b #c\" # spaced hash\n";
        for lang in ["ini", "properties"] {
            let ext = extract_with_fallback(lang, ini, &LineIndex::new(ini));
            let comments: Vec<&str> = ext.comments.iter().map(|c| raw_text(ini, c)).collect();
            assert_eq!(
                comments,
                vec!["# bom hash", "; inline semi", "# spaced hash"],
                "{lang}: respects # boundary and ; anywhere"
            );
        }
    }

    #[test]
    fn covers_hash_semicolon_and_percent_profiles() {
        // Elixir (triple double + triple single with backslash) and Julia (triple double only).
        let ex = "a = '''escaped \\''' # inside'''\nb = `cmd # in backtick`\n# real ex\n";
        for lang in ["elixir", "ex"] {
            let ext = extract_with_fallback(lang, ex, &LineIndex::new(ex));
            assert_eq!(ext.comments.len(), 1, "{lang}: only real comment");
            assert_eq!(raw_text(ex, &ext.comments[0]), "# real ex");
        }
        let jl = "s = \"\"\"multi\n# fake\n\"\"\"\n# real julia\n";
        let jl_ext = extract_with_fallback("julia", jl, &LineIndex::new(jl));
        assert_eq!(jl_ext.comments.len(), 1, "julia triple-double shields #");
        assert_eq!(raw_text(jl, &jl_ext.comments[0]), "# real julia");

        // Ruby/Perl/R/Nix/GraphQL hash + double/single/backtick strings.
        let hash_src = "a = \"# no\"\nb = '# no'\nc = `# no`\n# real hash\n";
        for lang in ["ruby", "rb", "perl", "pl", "r", "nix", "graphql"] {
            let ext = extract_with_fallback(lang, hash_src, &LineIndex::new(hash_src));
            assert_eq!(ext.comments.len(), 1, "{lang}: only real # comment");
            assert_eq!(raw_text(hash_src, &ext.comments[0]), "# real hash");
            assert_eq!(ext.strings.len(), 3, "{lang}: all 3 quote styles");
        }

        // Lisp/Scheme/Elisp: quoted symbol `'sym` does not open a string, nested #| |# works.
        let lisp = "(setq x 'foo) ;; double semi\n#| outer #| inner |# end |#\n; single\n";
        for lang in ["lisp", "scheme", "elisp"] {
            let ext = extract_with_fallback(lang, lisp, &LineIndex::new(lisp));
            assert_eq!(ext.comments.len(), 3, "{lang}: ;; + nested #| |# + ;");
            assert_eq!(
                ext.comments[0].kind,
                CommentKind::Line {
                    prefix: ";;".to_owned(),
                },
                "{lang}: longest ;; prefix"
            );
            assert_eq!(
                raw_text(lisp, &ext.comments[1]),
                "#| outer #| inner |# end |#",
                "{lang}: nested block kept intact"
            );
        }

        // Clojure/ASM: ;; and ; without #| |# or single-quote strings.
        let asm = "mov rax, 'A ; asm comment\n;; header\n";
        for lang in ["clojure", "clj", "asm", "nasm"] {
            let ext = extract_with_fallback(lang, asm, &LineIndex::new(asm));
            assert_eq!(ext.comments.len(), 2, "{lang}: ; and ;; comments");
        }

        // LaTeX/TeX/MATLAB/Erlang/Prolog: %% and %, single apostrophe/transpose safe.
        let mat = "B = A' % transpose comment\n%% section\n";
        for lang in ["latex", "tex", "matlab", "erlang", "prolog"] {
            let ext = extract_with_fallback(lang, mat, &LineIndex::new(mat));
            assert_eq!(ext.comments.len(), 2, "{lang}: % and %% comments");
            assert_eq!(
                ext.comments[1].kind,
                CommentKind::Line {
                    prefix: "%%".to_owned(),
                },
                "{lang}: longest %% prefix"
            );
        }

        // Shell aliases and HCL alias.
        let sh = "echo 'C:\\' `echo # in tick` # real sh\n";
        for lang in ["shellscript", "bash", "sh", "zsh"] {
            let ext = extract_with_fallback(lang, sh, &LineIndex::new(sh));
            assert_eq!(ext.comments.len(), 1, "{lang}: only real sh comment");
            assert_eq!(raw_text(sh, &ext.comments[0]), "# real sh");
        }
        let hcl = "note = don't # hcl hash\n// hcl slash\n";
        let hcl_ext = extract_with_fallback("hcl", hcl, &LineIndex::new(hcl));
        assert_eq!(hcl_ext.comments.len(), 2, "hcl apostrophe safe");
    }

    #[test]
    fn covers_slash_dash_and_default_fallback_profiles() {
        // PHP supports //, #, /** */, /* */, and backtick strings.
        let php = "<?php\n$a = `echo # fake`;\n/** doc */\n# hash\n// slash\n";
        let php_ext = extract_with_fallback("php", php, &LineIndex::new(php));
        assert_eq!(php_ext.comments.len(), 3, "php /** + # + //");
        assert_eq!(php_ext.strings.len(), 1, "php backtick string");

        // Elm nested block comments + apostrophe identifier safety.
        let elm = "let x' = 'a' -- elm line\n{- a {- b -} c -}\n";
        let elm_ext = extract_with_fallback("elm", elm, &LineIndex::new(elm));
        assert_eq!(elm_ext.comments.len(), 2, "elm line + nested block");

        // Dart & Groovy support both triple-double and triple-single with backslash escape.
        let dart =
            "var a = \"\"\"escaped \\\"\"\" // fake\"\"\";\nvar b = '''// fake''';\n// real\n";
        for lang in ["dart", "groovy"] {
            let ext = extract_with_fallback(lang, dart, &LineIndex::new(dart));
            assert_eq!(ext.comments.len(), 1, "{lang}: only real // comment");
            assert_eq!(raw_text(dart, &ext.comments[0]), "// real");
        }

        // Swift nested /*! */ and backslash-escaped triple-double; backtick is NOT a string.
        let swift = concat!(
            "/*! inner /* nested */ doc */\n",
            "let s = \"\"\"has \\\"\"\" // fake\"\"\"\n",
            "let `class` = 1 // after backtick ident\n",
        );
        let sw_ext = extract_with_fallback("swift", swift, &LineIndex::new(swift));
        assert_eq!(sw_ext.comments.len(), 2, "swift nested /*! and //");
        assert_eq!(
            raw_text(swift, &sw_ext.comments[0]),
            "/*! inner /* nested */ doc */",
            "swift nested /*! preserved"
        );
        assert_eq!(
            raw_text(swift, &sw_ext.comments[1]),
            "// after backtick ident",
            "swift backtick identifiers do not break comments"
        );

        // SQL backtick identifier containing `--`.
        let sql = "SELECT `col -- name` FROM t -- real sql\n";
        let sql_ext = extract_with_fallback("sql", sql, &LineIndex::new(sql));
        assert_eq!(sql_ext.comments.len(), 1, "sql backtick shields --");
        assert_eq!(raw_text(sql, &sql_ext.comments[0]), "-- real sql");

        // Default C-style fallback (unknown language and >32 byte language ID).
        let long_lang = "unknown-language-identifier-over-32-bytes";
        let cstyle = "/// doc\n//! inner\n/*! block doc */\nvar s = `// in tick`;\n// tail\n";
        for lang in ["scss", "less", "zig", "unknown-lang", long_lang] {
            let ext = extract_with_fallback(lang, cstyle, &LineIndex::new(cstyle));
            assert_eq!(ext.comments.len(), 4, "{lang}: C-style default comments");
            assert_eq!(
                ext.comments[0].kind,
                CommentKind::Line {
                    prefix: "///".to_owned(),
                },
                "{lang}: /// prefix"
            );
            assert_eq!(
                ext.comments[1].kind,
                CommentKind::Line {
                    prefix: "//!".to_owned(),
                },
                "{lang}: //! prefix"
            );
            assert_eq!(
                ext.comments[2].kind,
                CommentKind::Block {
                    open: "/*!".to_owned(),
                    close: "*/".to_owned(),
                },
                "{lang}: /*! block"
            );
        }
    }

    #[test]
    fn handles_unclosed_delimiters_escapes_utf8_and_eols() {
        // Empty and whitespace-only inputs produce nothing.
        for src in ["", "   \t\r\n"] {
            let ext = extract_with_fallback("rust", src, &LineIndex::new(src));
            assert_eq!(ext.comments, Vec::<RawComment>::new(), "no comments");
            assert_eq!(ext.strings, Vec::<StringSpan>::new(), "no strings");
        }

        // Unclosed single/double quotes terminate on LF/CR; stray backtick / trailing escape at EOF stay safe.
        let unclosed = "let a = \"unclosed\n// after lf\rlet b = 'unclosed\r// after cr\nlet c = `stray\n// after stray tick\n\"eof\\";
        let u_ext = extract_with_fallback("jsonc", unclosed, &LineIndex::new(unclosed));
        let u_comments: Vec<&str> = u_ext
            .comments
            .iter()
            .map(|c| raw_text(unclosed, c))
            .collect();
        assert_eq!(
            u_comments,
            vec!["// after lf", "// after cr", "// after stray tick"],
            "unclosed strings must not swallow subsequent comments"
        );

        // PowerShell backtick CRLF continuation keeps string intact across CRLF.
        let ps = "$s = \"line1 `\r\nline2 # fake\" # real ps\n";
        let ps_ext = extract_with_fallback("ps1", ps, &LineIndex::new(ps));
        assert_eq!(ps_ext.comments.len(), 1, "ps backtick CRLF continuation");
        assert_eq!(raw_text(ps, &ps_ext.comments[0]), "# real ps");

        // Unclosed nested block comment consumes to EOF and trims trailing newline.
        let nested_eof = "/* outer /* inner */ still open\r\n";
        let ne_ext = extract_with_fallback("kotlin", nested_eof, &LineIndex::new(nested_eof));
        assert_eq!(ne_ext.comments.len(), 1, "unclosed nested block emitted");
        assert_eq!(
            raw_text(nested_eof, &ne_ext.comments[0]),
            "/* outer /* inner */ still open",
            "trailing CRLF trimmed from unclosed nested block"
        );

        // Unclosed Lua long-bracket comment and long-bracket string consume to EOF safely.
        let lua_unclosed_comment = "--[=[ unclosed lua block\nstill in comment\n";
        let lua_cmt_ext = extract_with_fallback(
            "lua",
            lua_unclosed_comment,
            &LineIndex::new(lua_unclosed_comment),
        );
        assert_eq!(lua_cmt_ext.comments.len(), 1, "unclosed lua block emitted");
        assert_eq!(lua_cmt_ext.comments[0].end_line, 1, "trailing LF trimmed");

        let lua_unclosed_str = "local s = [=[ unclosed string\n-- not a comment";
        let lua_str_ext =
            extract_with_fallback("lua", lua_unclosed_str, &LineIndex::new(lua_unclosed_str));
        assert_eq!(
            lua_str_ext.comments,
            Vec::<RawComment>::new(),
            "unclosed lua long-bracket string consumes to EOF"
        );
        assert_eq!(lua_str_ext.strings.len(), 1, "unclosed lua string emitted");

        // CMake identifier[[...]] is NOT a raw bracket argument; unclosed bracket arg doesn't eat file.
        let cmake = "foo[[not_arg]] # after ident\nmessage([[unclosed\n# still real\n";
        let cm_ext = extract_with_fallback("cmake", cmake, &LineIndex::new(cmake));
        let cm_comments: Vec<&str> = cm_ext.comments.iter().map(|c| raw_text(cmake, c)).collect();
        assert_eq!(
            cm_comments,
            vec!["# after ident", "# still real"],
            "cmake bracket boundary and unclosed arg handled cleanly"
        );

        // Multi-byte UTF-8 / emoji inside triple quotes and nested block comments.
        let utf8_swift = "/* 🚀 /* 中文 */ 结束 */\nlet s = \"\"\"😀\\n中文\"\"\"\n// 注释🎉\n";
        let sw_ext = extract_with_fallback("swift", utf8_swift, &LineIndex::new(utf8_swift));
        assert_eq!(sw_ext.comments.len(), 2, "utf8 nested block + line");
        assert_eq!(raw_text(utf8_swift, &sw_ext.comments[1]), "// 注释🎉");
        assert_eq!(sw_ext.strings.len(), 1, "utf8 triple string extracted");
    }

    #[test]
    fn handles_deep_nesting_non_nested_blocks_doubled_quotes_and_triple_escapes() {
        // 3-level nested block comments in Kotlin, Haskell, and Lisp.
        for (lang, src, expected) in [
            (
                "kotlin",
                "/* 1 /* 2 /* 3 */ 2 */ 1 */\n// tail\n",
                "/* 1 /* 2 /* 3 */ 2 */ 1 */",
            ),
            (
                "haskell",
                "{- 1 {- 2 {- 3 -} 2 -} 1 -}\n-- tail\n",
                "{- 1 {- 2 {- 3 -} 2 -} 1 -}",
            ),
            (
                "lisp",
                "#| 1 #| 2 #| 3 |# 2 |# 1 |#\n; tail\n",
                "#| 1 #| 2 #| 3 |# 2 |# 1 |#",
            ),
        ] {
            let ext = extract_with_fallback(lang, src, &LineIndex::new(src));
            assert_eq!(ext.comments.len(), 2, "{lang}: 3-level nested + tail");
            assert_eq!(
                raw_text(src, &ext.comments[0]),
                expected,
                "{lang}: outer close matched"
            );
        }

        // Non-nested block comments close on the first closing marker.
        let c_non_nested = "/* a /* b */ // after first close\n";
        let cnn = extract_with_fallback("csharp", c_non_nested, &LineIndex::new(c_non_nested));
        assert_eq!(cnn.comments.len(), 2, "C# /* */ is non-nested");
        assert_eq!(raw_text(c_non_nested, &cnn.comments[0]), "/* a /* b */");
        assert_eq!(
            raw_text(c_non_nested, &cnn.comments[1]),
            "// after first close"
        );

        let ps_non_nested = "<# a <# b #> # after ps close\n";
        let pnn =
            extract_with_fallback("powershell", ps_non_nested, &LineIndex::new(ps_non_nested));
        assert_eq!(pnn.comments.len(), 2, "PowerShell <# #> is non-nested");
        assert_eq!(
            raw_text(ps_non_nested, &pnn.comments[1]),
            "# after ps close"
        );

        // Unclosed C# verbatim string at EOF does not swallow trailing comment; doubled "" works.
        let cs_edge =
            "var a = @\"\"\"\"; // after doubled quote\nvar b = @\"unclosed\n// still real\n";
        let cse = extract_with_fallback("cs", cs_edge, &LineIndex::new(cs_edge));
        let cs_comments: Vec<&str> = cse.comments.iter().map(|c| raw_text(cs_edge, c)).collect();
        assert_eq!(
            cs_comments,
            vec!["// after doubled quote", "// still real"],
            "C# doubled verbatim quote and unclosed verbatim handled"
        );

        // Escaped backslash before closing triple quote + escaped CRLF inside triple quote.
        let py_esc = "a = \"\"\"ends with \\\\\"\"\" # after escaped backslash\nb = \"\"\"line1\\\r\nline2\"\"\" # after crlf\n";
        let pye = extract_with_fallback("  Python \t", py_esc, &LineIndex::new(py_esc));
        let py_comments: Vec<&str> = pye.comments.iter().map(|c| raw_text(py_esc, c)).collect();
        assert_eq!(
            py_comments,
            vec!["# after escaped backslash", "# after crlf"],
            "triple-quote backslash escapes and case-insensitive language ID"
        );

        // Case-insensitive and whitespace-padded fallback language IDs.
        let sql = "SELECT '' || '''' || 'a''b''c'; -- ok\n";
        let sqle = extract_with_fallback("  SQL ", sql, &LineIndex::new(sql));
        assert_eq!(sqle.comments.len(), 1, "SQL doubled single-quote runs");
        assert_eq!(raw_text(sql, &sqle.comments[0]), "-- ok");
    }

    #[test]
    fn verifies_utf16_ranges_leveled_brackets_and_haskell_char_escapes() {
        // UTF-16 positions with emoji surrogate pair before string and comment.
        let src = "let 🚀 = \"中😀\"; // end\n";
        let ext = extract_with_fallback("csharp", src, &LineIndex::new(src));
        assert_eq!(ext.strings.len(), 1, "1 string");
        // `let ` (4) + `🚀` (2) + ` = ` (3) = col 9; `"中😀"` = 1+1+2+1 = 5 UTF-16 units -> col 14.
        assert_eq!(
            ext.strings[0].range.start,
            rstrans_protocol::types::Position {
                line: 0,
                character: 9,
            },
            "fallback string start UTF-16 col"
        );
        assert_eq!(
            ext.strings[0].range.end,
            rstrans_protocol::types::Position {
                line: 0,
                character: 14,
            },
            "fallback string end UTF-16 col"
        );
        assert_eq!(ext.comments.len(), 1, "1 trailing comment");
        assert_eq!(ext.comments[0].start_line, 0);
        assert_eq!(ext.comments[0].end_line, 0);

        // Lua and CMake higher-level brackets ignore lower-level closing sequences inside.
        let lua = "local s = [==[ keep ]=] and ]] inside ]==]\n--[==[ cmt ]=] end ]==]\n-- tail\n";
        let lua_ext = extract_with_fallback("lua", lua, &LineIndex::new(lua));
        assert_eq!(lua_ext.strings.len(), 1, "single level-2 lua string");
        assert_eq!(lua_ext.strings[0].content, " keep ]=] and ]] inside ");
        assert_eq!(lua_ext.comments.len(), 2, "level-2 block + line comment");
        assert_eq!(
            raw_text(lua, &lua_ext.comments[0]),
            "--[==[ cmt ]=] end ]==]"
        );

        let cmake = "message([==[ inner ]] # fake ]==])\n#[==[ block ]=] end ]==]\n# real\n";
        let cm_ext = extract_with_fallback("cmake", cmake, &LineIndex::new(cmake));
        assert_eq!(cm_ext.strings.len(), 1, "level-2 cmake bracket arg");
        assert_eq!(cm_ext.strings[0].content, " inner ]] # fake ");
        assert_eq!(cm_ext.comments.len(), 2, "level-2 cmake block + line");
        assert_eq!(raw_text(cmake, &cm_ext.comments[1]), "# real");

        // Haskell escaped single-quote and backslash char literals don't eat trailing comments.
        let hs = "let q = '\\''\nlet b = '\\\\' -- after escaped backslash\n";
        let hs_ext = extract_with_fallback("haskell", hs, &LineIndex::new(hs));
        assert_eq!(hs_ext.comments.len(), 1, "haskell escaped char literals");
        assert_eq!(
            raw_text(hs, &hs_ext.comments[0]),
            "-- after escaped backslash"
        );
    }
}
