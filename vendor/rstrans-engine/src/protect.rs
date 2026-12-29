//! Placeholder, code, URL, format-specifier, and glossary term protection.
//!
//! Uses a segment-based masking pipeline so earlier rules (fenced code, inline code, URLs)
//! are never double-masked by later rules (format specifiers, glossary terms).

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

use crate::glossary::{Glossary, find_term_span};

static RE_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https?://[A-Za-z0-9\-._~:/?#\[\]@!$&'()*+,;=%]+").expect("valid URL regex")
});
static RE_DOLLAR_BRACE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$\{[A-Za-z_][A-Za-z0-9_.\-]*\}").expect("valid dollar-brace regex")
});
static RE_BRACE_PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\{[A-Za-z0-9_.,\-]*(?:![rsa])?(?::[^}\n\r]*)?\}")
        .expect("valid brace placeholder regex")
});
// Exclude ' ' from printf flags so English prose like "Save 50% of time" or "100% done"
// is never misclassified as a format specifier.
static RE_PRINTF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"%(?:\d+\$)?[+\-#0]*(?:\d+|\*)?(?:\.(?:\d+|\*))?(?:hh|ll|[hljztL])?[sdicbTqfuxXoeEgGvVp%]",
    )
    .expect("valid printf regex")
});
static RE_NOTRANSLATE_SPAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?is)<span\b[^>]*(?:\bclass\s*=\s*(?:["'][^"']*\bnotranslate\b[^"']*["']|notranslate\b)|\btranslate\s*=\s*(?:["']no["']|no\b))[^>]*>(.*?)</span>"#,
    )
    .expect("valid notranslate span regex")
});
static RE_BR_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<br\s*/?>").expect("valid br tag regex"));

/// Wire format used to shield protected spans during translation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProtectionStyle {
    /// HTML `<span class="notranslate" translate="no">...</span>` wrappers (for `google2`, `bing`).
    HtmlSpan,
    /// Opaque `__RST{n}__` placeholder tokens (for `google`, `openaiCompatible`).
    OpaqueToken,
}

/// Single masked span recorded during [`protect`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placeholder {
    /// Placeholder token embedded in the masked text (for `OpaqueToken` mode).
    pub token: String,
    /// Original source substring that was masked.
    pub original: String,
    /// Final string expected after restoration (`original` for DNT/code, target term for glossary overrides).
    pub replacement: String,
}

/// Masked text paired with the metadata required to restore it after translation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedText {
    /// Text safe to send to a translation provider.
    pub masked: String,
    /// Style used to produce `masked`.
    pub style: ProtectionStyle,
    /// Ordered placeholders inserted into `masked`.
    pub placeholders: Vec<Placeholder>,
}

/// Outcome of restoring protected spans inside translated output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreResult {
    /// Restored text with protected spans and glossary replacements applied.
    pub text: String,
    /// Placeholders whose tokens or expected values could not be found in the translation.
    pub missing_tokens: Vec<String>,
}

enum Segment<'a> {
    Plain(&'a str),
    Protected(usize),
}

#[derive(Clone, Copy)]
enum TermMode<'a> {
    Override(&'a str),
    PreserveMatched,
}

/// Mask code blocks, inline code, URLs, format placeholders, and glossary terms in `text`.
pub fn protect(text: &str, style: ProtectionStyle, glossary: &Glossary) -> ProtectedText {
    let mut segments = vec![Segment::Plain(text)];
    let mut scratch: Vec<Segment<'_>> = Vec::with_capacity(8);
    let mut placeholders: Vec<Placeholder> = Vec::new();
    let token_prefix = match style {
        ProtectionStyle::OpaqueToken => unique_token_prefix(text, glossary),
        ProtectionStyle::HtmlSpan => Cow::Borrowed(""),
    };

    // 1. Fenced code blocks (3+ backticks or tildes matching closing fence length)
    apply_fenced_code_rule(
        &mut segments,
        &mut scratch,
        &mut placeholders,
        &token_prefix,
    );
    // 2. Inline code spans (CommonMark single- and multi-backtick runs on one line)
    apply_inline_code_rule(
        &mut segments,
        &mut scratch,
        &mut placeholders,
        &token_prefix,
    );
    // 3. URLs (ASCII only; trim trailing prose punctuation and preserve balanced `()` and `[]`)
    apply_url_rule(
        &mut segments,
        &mut scratch,
        &mut placeholders,
        &token_prefix,
    );
    // 4. Format placeholders (${var}, {0}/{name}/{:?}/{x!r}, %s/%ld/%zu/%c/%T/...)
    apply_regex_rule(
        &mut segments,
        &mut scratch,
        &mut placeholders,
        &RE_DOLLAR_BRACE,
        &token_prefix,
    );
    apply_regex_rule(
        &mut segments,
        &mut scratch,
        &mut placeholders,
        &RE_BRACE_PLACEHOLDER,
        &token_prefix,
    );
    apply_printf_rule(
        &mut segments,
        &mut scratch,
        &mut placeholders,
        &token_prefix,
    );

    // 5. Explicit glossary terms and do-not-translate entries
    if glossary.is_enabled() {
        apply_glossary_rules(
            &mut segments,
            &mut scratch,
            &mut placeholders,
            glossary,
            &token_prefix,
        );
    }

    let mut masked = String::with_capacity(text.len() + placeholders.len() * 24);
    for seg in segments {
        match seg {
            Segment::Plain(s) => match style {
                ProtectionStyle::HtmlSpan => encode_html_fragment_into(s, &mut masked),
                ProtectionStyle::OpaqueToken => masked.push_str(s),
            },
            Segment::Protected(idx) => {
                let ph = &placeholders[idx];
                match style {
                    ProtectionStyle::HtmlSpan => {
                        masked.push_str(r#"<span class="notranslate" translate="no">"#);
                        encode_html_fragment_into(&ph.replacement, &mut masked);
                        masked.push_str("</span>");
                    }
                    ProtectionStyle::OpaqueToken => masked.push_str(&ph.token),
                }
            }
        }
    }

    ProtectedText {
        masked,
        style,
        placeholders,
    }
}

/// Restore masked placeholders and verify whether every protected span survived translation.
pub fn restore(protected: &ProtectedText, translated: &str) -> RestoreResult {
    if protected.style == ProtectionStyle::OpaqueToken && protected.placeholders.is_empty() {
        return RestoreResult {
            text: translated.to_owned(),
            missing_tokens: Vec::new(),
        };
    }

    match protected.style {
        ProtectionStyle::HtmlSpan => restore_html_spans(protected, translated),
        ProtectionStyle::OpaqueToken => restore_opaque_tokens(protected, translated),
    }
}

/// Escape raw text as HTML and normalize `\r\n`, `\n`, and standalone `\r` to `<br>` into `out`.
fn encode_html_fragment_into(raw: &str, out: &mut String) {
    let escaped = html_escape::encode_text(raw);
    encode_escaped_html_newlines_into(&escaped, out);
}

fn encode_escaped_html_newlines_into(escaped: &str, out: &mut String) {
    if !escaped.contains(['\n', '\r']) {
        out.push_str(escaped);
        return;
    }
    let bytes = escaped.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            out.push_str(&escaped[start..i]);
            out.push_str("<br>");
            i += if bytes.get(i + 1) == Some(&b'\n') {
                2
            } else {
                1
            };
            start = i;
        } else if bytes[i] == b'\n' {
            out.push_str(&escaped[start..i]);
            out.push_str("<br>");
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < escaped.len() {
        out.push_str(&escaped[start..]);
    }
}

#[cfg(test)]
fn encode_html_fragment(raw: &str) -> Cow<'_, str> {
    let escaped = html_escape::encode_text(raw);
    if !escaped.contains(['\n', '\r']) {
        return escaped;
    }
    let mut out = String::with_capacity(escaped.len() + 16);
    encode_escaped_html_newlines_into(&escaped, &mut out);
    Cow::Owned(out)
}

fn normalize_eols_to_lf(s: &str) -> Cow<'_, str> {
    if !s.contains('\r') {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            out.push_str(&s[start..i]);
            out.push('\n');
            i += if bytes.get(i + 1) == Some(&b'\n') {
                2
            } else {
                1
            };
            start = i;
        } else {
            i += 1;
        }
    }
    if start < s.len() {
        out.push_str(&s[start..]);
    }
    Cow::Owned(out)
}

/// Restore `<br>` tags to `\n` and decode HTML entities strictly once directly into `out`.
fn decode_html_fragment_into(raw: &str, out: &mut String) {
    if !raw.contains('<') && !raw.contains('&') {
        out.push_str(raw);
        return;
    }
    let with_newlines = RE_BR_TAG.replace_all(raw, "\n");
    out.push_str(&html_escape::decode_html_entities(&with_newlines));
}

#[cfg(test)]
fn decode_html_fragment(raw: &str) -> Cow<'_, str> {
    if !raw.contains('<') && !raw.contains('&') {
        return Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len());
    decode_html_fragment_into(raw, &mut out);
    Cow::Owned(out)
}

fn restore_html_spans(protected: &ProtectedText, translated: &str) -> RestoreResult {
    let mut text = String::with_capacity(translated.len());
    let mut last_end = 0usize;

    for caps in RE_NOTRANSLATE_SPAN.captures_iter(translated) {
        let Some(full_match) = caps.get(0) else {
            continue;
        };
        if full_match.start() > last_end {
            decode_html_fragment_into(&translated[last_end..full_match.start()], &mut text);
        }
        let inner = caps.get(1).map_or("", |m| m.as_str());
        decode_html_fragment_into(inner, &mut text);
        last_end = full_match.end();
    }
    if last_end < translated.len() {
        decode_html_fragment_into(&translated[last_end..], &mut text);
    }

    let mut missing_tokens = Vec::new();
    for ph in &protected.placeholders {
        let rep_lf = normalize_eols_to_lf(&ph.replacement);
        let orig_lf = normalize_eols_to_lf(&ph.original);
        // Restore exact CR/CRLF line endings for protected spans whose source contained '\r'.
        if ph.replacement.contains('\r')
            && !text.contains(&ph.replacement)
            && text.contains(rep_lf.as_ref())
        {
            text = text.replace(rep_lf.as_ref(), &ph.replacement);
        }
        if !text.contains(&ph.replacement)
            && !text.contains(&ph.original)
            && !text.contains(rep_lf.as_ref())
            && !text.contains(orig_lf.as_ref())
        {
            missing_tokens.push(ph.original.clone());
        }
    }

    RestoreResult {
        text,
        missing_tokens,
    }
}

/// Single left-to-right scan restoring all opaque tokens in `translated`.
///
/// Prevents cascading corruption (a replacement containing another token string is never
/// re-scanned) and eliminates O(N) intermediate string reallocations.
fn restore_opaque_tokens(protected: &ProtectedText, translated: &str) -> RestoreResult {
    let parsed: Vec<Option<(&str, &str)>> = protected
        .placeholders
        .iter()
        .map(|ph| split_token_parts(&ph.token))
        .collect();
    let mut seen = vec![false; protected.placeholders.len()];

    let mut out: Option<String> = None;
    let mut last_copied = 0usize;
    let mut search_from = 0usize;

    // Fast lookup when every placeholder shares a single prefix (always true from `protect`).
    let common_prefix = parsed
        .first()
        .copied()
        .flatten()
        .map(|(p, _)| p)
        .filter(|&common| {
            parsed
                .iter()
                .all(|entry| entry.is_some_and(|(p, _)| p == common))
        });

    while let Some(rel) = translated.get(search_from..).and_then(|s| s.find("__")) {
        let start = search_from + rel;
        let after_open = skip_ws(translated, start + 2);

        let matched = if let Some(prefix) = common_prefix {
            match_common_prefix_token(translated, after_open, prefix, &parsed)
        } else {
            match_any_token(translated, after_open, &parsed)
        };

        if let Some((idx, end)) = matched {
            let buf = out.get_or_insert_with(|| String::with_capacity(translated.len()));
            buf.push_str(&translated[last_copied..start]);
            buf.push_str(&protected.placeholders[idx].replacement);
            seen[idx] = true;
            last_copied = end;
            search_from = end;
        } else {
            // Advance by 1 so overlapping runs like "___rst0__" still match at offset +1.
            search_from = start + 1;
        }
    }

    let text = if let Some(mut buf) = out {
        buf.push_str(&translated[last_copied..]);
        buf
    } else {
        translated.to_owned()
    };

    let missing_tokens = protected
        .placeholders
        .iter()
        .zip(seen)
        .filter(|(_, was_seen)| !was_seen)
        .map(|(ph, _)| ph.token.clone())
        .collect();

    RestoreResult {
        text,
        missing_tokens,
    }
}

fn match_common_prefix_token(
    text: &str,
    cursor: usize,
    prefix: &str,
    parsed: &[Option<(&str, &str)>],
) -> Option<(usize, usize)> {
    let after_prefix = match_ascii_ci(text, cursor, prefix)?;
    let digit_start = skip_ws(text, after_prefix);
    let rest = text.get(digit_start..)?;
    let digit_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digit_len == 0 {
        return None;
    }
    let digits = &rest[..digit_len];
    let after_digits = skip_ws(text, digit_start + digit_len);
    if !text
        .get(after_digits..)
        .is_some_and(|s| s.starts_with("__"))
    {
        return None;
    }
    let end = after_digits + 2;
    if let Ok(idx) = digits.parse::<usize>()
        && parsed
            .get(idx)
            .copied()
            .flatten()
            .is_some_and(|(_, expected_digits)| expected_digits == digits)
    {
        return Some((idx, end));
    }
    // Fallback linear match if indices weren't dense 0..N or overflowed usize.
    parsed
        .iter()
        .enumerate()
        .find_map(|(i, entry)| entry.is_some_and(|(_, d)| d == digits).then_some((i, end)))
}

fn match_any_token(
    text: &str,
    cursor: usize,
    parsed: &[Option<(&str, &str)>],
) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize, usize)> = None;
    for (idx, entry) in parsed.iter().enumerate() {
        let Some((prefix, digits)) = *entry else {
            continue;
        };
        let Some(after_prefix) = match_ascii_ci(text, cursor, prefix) else {
            continue;
        };
        let after_ws1 = skip_ws(text, after_prefix);
        let Some(after_digits) = match_ascii_ci(text, after_ws1, digits) else {
            continue;
        };
        let after_ws2 = skip_ws(text, after_digits);
        if text.get(after_ws2..).is_some_and(|s| s.starts_with("__")) {
            let end = after_ws2 + 2;
            let key_len = prefix.len() + digits.len();
            if best.is_none_or(|(_, _, prev_len)| key_len > prev_len) {
                best = Some((idx, end, key_len));
            }
        }
    }
    best.map(|(idx, end, _)| (idx, end))
}

fn split_token_parts(token: &str) -> Option<(&str, &str)> {
    let core = token.strip_prefix("__")?.strip_suffix("__")?;
    let digit_start = core
        .char_indices()
        .rev()
        .find(|(_, c)| !c.is_ascii_digit())
        .map_or(0, |(i, c)| i + c.len_utf8());
    let (prefix, digits) = core.split_at(digit_start);
    if prefix.is_empty() || digits.is_empty() {
        return None;
    }
    Some((prefix, digits))
}

fn skip_ws(text: &str, mut cursor: usize) -> usize {
    if let Some(rest) = text.get(cursor..) {
        for ch in rest.chars() {
            if ch.is_whitespace() {
                cursor += ch.len_utf8();
            } else {
                break;
            }
        }
    }
    cursor
}

fn match_ascii_ci(text: &str, cursor: usize, expected: &str) -> Option<usize> {
    let end = cursor.checked_add(expected.len())?;
    let slice = text.get(cursor..end)?;
    slice.eq_ignore_ascii_case(expected).then_some(end)
}

/// Return the end byte offset (exclusive of line terminator) of a `CommonMark` §4.5 fenced
/// code block starting at `fence_start` (opening backtick/tilde run), or `None` if invalid.
/// Supports `\r\n`, `\n`, and standalone `\r` line breaks.
pub(crate) fn find_fenced_code_block_end(bytes: &[u8], fence_start: usize) -> Option<usize> {
    let ch = *bytes.get(fence_start)?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let fence_len = bytes[fence_start..]
        .iter()
        .take_while(|&&b| b == ch)
        .count();
    if fence_len < 3 {
        return None;
    }
    let after_fence = fence_start + fence_len;
    let line_end = bytes[after_fence..]
        .iter()
        .position(|&b| matches!(b, b'\n' | b'\r'))
        .map_or(bytes.len(), |rel| after_fence + rel);
    if ch == b'`' && bytes[after_fence..line_end].contains(&b'`') {
        return None;
    }
    if line_end == bytes.len() {
        return Some(bytes.len());
    }

    let open_line_start = bytes[..fence_start]
        .iter()
        .rposition(|&b| matches!(b, b'\n' | b'\r'))
        .map_or(0, |idx| idx + 1);
    let open_prefix = &bytes[open_line_start..fence_start];
    let mut scan = advance_eol(bytes, line_end);
    while scan < bytes.len() {
        let mut lp = scan;
        while lp < bytes.len() && matches!(bytes[lp], b' ' | b'\t') {
            lp += 1;
        }
        let close_prefix = &bytes[scan..lp];
        let is_cm_indent = |s: &[u8]| s.len() <= 3 && s.iter().all(|&b| b == b' ');
        let valid_indent = close_prefix
            .strip_prefix(open_prefix)
            .is_some_and(is_cm_indent)
            || (is_cm_indent(open_prefix) && is_cm_indent(close_prefix));
        let close_len = bytes[lp..].iter().take_while(|&&b| b == ch).count();
        let close_after = lp + close_len;
        let close_line_end = bytes[close_after..]
            .iter()
            .position(|&b| matches!(b, b'\n' | b'\r'))
            .map_or(bytes.len(), |rel| close_after + rel);
        if valid_indent
            && close_len >= fence_len
            && bytes[close_after..close_line_end]
                .iter()
                .all(|&b| matches!(b, b' ' | b'\t'))
        {
            return Some(close_line_end);
        }
        scan = advance_eol(bytes, close_line_end);
    }
    // CommonMark §4.5: an unclosed fenced code block extends to EOF.
    Some(bytes.len())
}

pub(crate) fn advance_eol(bytes: &[u8], pos: usize) -> usize {
    match bytes.get(pos) {
        Some(b'\r') if bytes.get(pos + 1) == Some(&b'\n') => pos + 2,
        Some(b'\r' | b'\n') => pos + 1,
        _ => pos,
    }
}

/// Match a single-line `CommonMark` inline code span starting at `start` (stopping on `\n`/`\r`).
pub(crate) fn try_skip_inline_code_span(bytes: &[u8], start: usize) -> Option<usize> {
    if *bytes.get(start)? != b'`' {
        return None;
    }
    let open_ticks = bytes[start..].iter().take_while(|&&b| b == b'`').count();
    let mut j = start + open_ticks;
    while j < bytes.len() {
        if matches!(bytes[j], b'\n' | b'\r') {
            return None;
        }
        if bytes[j] == b'`' {
            let close_ticks = bytes[j..].iter().take_while(|&&b| b == b'`').count();
            if close_ticks == open_ticks {
                return (j > start + open_ticks).then_some(j + close_ticks);
            }
            j += close_ticks;
            continue;
        }
        j += 1;
    }
    None
}

fn contains_token_stem_ci(haystack: &str, prefix: &str) -> bool {
    let stem = prefix.strip_prefix("__").unwrap_or(prefix);
    let stem_bytes = stem.as_bytes();
    if stem_bytes.is_empty() {
        return false;
    }
    let mut search = 0_usize;
    while let Some(rel) = haystack.get(search..).and_then(|s| s.find("__")) {
        let start = search + rel;
        let after_ws = skip_ws(haystack, start + 2);
        if haystack
            .as_bytes()
            .get(after_ws..after_ws + stem_bytes.len())
            .is_some_and(|slice| slice.eq_ignore_ascii_case(stem_bytes))
        {
            return true;
        }
        search = start + 1;
    }
    false
}

fn contains_prefix_ci(text: &str, glossary: &Glossary, prefix: &str) -> bool {
    if contains_token_stem_ci(text, prefix) {
        return true;
    }
    glossary.is_enabled()
        && glossary
            .terms()
            .iter()
            .any(|(_, dst)| contains_token_stem_ci(dst, prefix))
}

fn unique_token_prefix(text: &str, glossary: &Glossary) -> Cow<'static, str> {
    const DEFAULT_PREFIX: &str = "__RST";
    if !contains_prefix_ci(text, glossary, DEFAULT_PREFIX) {
        return Cow::Borrowed(DEFAULT_PREFIX);
    }
    let mut prefix = String::from(DEFAULT_PREFIX);
    while contains_prefix_ci(text, glossary, &prefix) {
        prefix.push('X');
    }
    Cow::Owned(prefix)
}

fn apply_rule_to_segments<'a, F>(
    segments: &mut Vec<Segment<'a>>,
    scratch: &mut Vec<Segment<'a>>,
    placeholders: &mut Vec<Placeholder>,
    token_prefix: &str,
    mut find_next: F,
) where
    F: FnMut(&str, usize) -> Option<(usize, usize, String)>,
{
    scratch.clear();
    for seg in segments.drain(..) {
        match seg {
            Segment::Protected(idx) => scratch.push(Segment::Protected(idx)),
            Segment::Plain(text) => {
                let mut cursor = 0;
                while let Some((start, end, replacement)) = find_next(text, cursor) {
                    if start > cursor {
                        scratch.push(Segment::Plain(&text[cursor..start]));
                    }
                    let original = text[start..end].to_owned();
                    let idx = placeholders.len();
                    let token = if token_prefix.is_empty() {
                        String::new()
                    } else {
                        format!("{token_prefix}{idx}__")
                    };
                    placeholders.push(Placeholder {
                        token,
                        original,
                        replacement,
                    });
                    scratch.push(Segment::Protected(idx));
                    cursor = end;
                }
                if cursor < text.len() {
                    scratch.push(Segment::Plain(&text[cursor..]));
                }
            }
        }
    }
    std::mem::swap(segments, scratch);
}

/// Match fenced code blocks starting at line start with 3+ backticks or tildes and closed by
/// a fence line using at least as many of the same character.
fn apply_fenced_code_rule<'a>(
    segments: &mut Vec<Segment<'a>>,
    scratch: &mut Vec<Segment<'a>>,
    placeholders: &mut Vec<Placeholder>,
    token_prefix: &str,
) {
    apply_rule_to_segments(
        segments,
        scratch,
        placeholders,
        token_prefix,
        |text, cursor| {
            let bytes = text.as_bytes();
            let mut i = cursor;
            while i < bytes.len() {
                let at_line_start = i == 0 || matches!(bytes[i - 1], b'\n' | b'\r');
                if at_line_start {
                    let mut p = i;
                    while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                        p += 1;
                    }
                    if let Some(end) = find_fenced_code_block_end(bytes, p) {
                        return Some((p, end, text[p..end].to_owned()));
                    }
                }
                let next_eol = bytes[i..]
                    .iter()
                    .position(|&b| matches!(b, b'\n' | b'\r'))
                    .map_or(bytes.len(), |rel| i + rel);
                i = advance_eol(bytes, next_eol);
            }
            None
        },
    );
}

/// Match `CommonMark` inline code spans (single or multi-backtick delimiters on a single line)
/// without leaving orphaned outer backticks when code contains nested backticks.
fn apply_inline_code_rule<'a>(
    segments: &mut Vec<Segment<'a>>,
    scratch: &mut Vec<Segment<'a>>,
    placeholders: &mut Vec<Placeholder>,
    token_prefix: &str,
) {
    apply_rule_to_segments(
        segments,
        scratch,
        placeholders,
        token_prefix,
        |text, cursor| {
            let bytes = text.as_bytes();
            let mut i = cursor;
            while i < bytes.len() {
                if bytes[i] != b'`' {
                    i += 1;
                    continue;
                }
                if let Some(end) = try_skip_inline_code_span(bytes, i) {
                    return Some((i, end, text[i..end].to_owned()));
                }
                let open_ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                i += open_ticks;
            }
            None
        },
    );
}

fn apply_url_rule<'a>(
    segments: &mut Vec<Segment<'a>>,
    scratch: &mut Vec<Segment<'a>>,
    placeholders: &mut Vec<Placeholder>,
    token_prefix: &str,
) {
    apply_rule_to_segments(
        segments,
        scratch,
        placeholders,
        token_prefix,
        |text, cursor| {
            for mat in RE_URL.find_iter(&text[cursor..]) {
                let trimmed_len = trim_url_trailing_punct(mat.as_str());
                if trimmed_len == 0 {
                    continue;
                }
                let start = cursor + mat.start();
                let end = start + trimmed_len;
                return Some((start, end, text[start..end].to_owned()));
            }
            None
        },
    );
}

fn trim_url_trailing_punct(raw: &str) -> usize {
    let mut end = raw.len();
    loop {
        let slice = &raw[..end];
        let Some(last) = slice.chars().next_back() else {
            break;
        };
        if matches!(last, '.' | ',' | ';' | ':' | '!' | '?') {
            end -= last.len_utf8();
        } else if last == '\'' {
            let quotes = slice.bytes().filter(|&b| b == b'\'').count();
            if quotes % 2 == 1 {
                end -= 1;
            } else {
                break;
            }
        } else if last == ')' {
            let opens = slice.bytes().filter(|&b| b == b'(').count();
            let closes = slice.bytes().filter(|&b| b == b')').count();
            if closes > opens {
                end -= 1;
            } else {
                break;
            }
        } else if last == ']' {
            let opens = slice.bytes().filter(|&b| b == b'[').count();
            let closes = slice.bytes().filter(|&b| b == b']').count();
            if closes > opens {
                end -= 1;
            } else {
                break;
            }
        } else {
            break;
        }
    }
    end
}

fn apply_printf_rule<'a>(
    segments: &mut Vec<Segment<'a>>,
    scratch: &mut Vec<Segment<'a>>,
    placeholders: &mut Vec<Placeholder>,
    token_prefix: &str,
) {
    apply_rule_to_segments(
        segments,
        scratch,
        placeholders,
        token_prefix,
        |text, cursor| {
            for mat in RE_PRINTF.find_iter(&text[cursor..]) {
                // Reject bare specifiers immediately followed by ASCII letters (e.g. "%done"),
                // while allowing qualified format specifiers adjacent to units (e.g. "%.2fms").
                let start = cursor + mat.start();
                let end = cursor + mat.end();
                let is_bare_single = mat.as_str().len() == 2 && !mat.as_str().ends_with('%');
                if is_bare_single
                    && text[end..]
                        .chars()
                        .next()
                        .is_some_and(|ch| ch.is_ascii_alphabetic())
                {
                    continue;
                }
                return Some((start, end, mat.as_str().to_owned()));
            }
            None
        },
    );
}

fn apply_regex_rule<'a>(
    segments: &mut Vec<Segment<'a>>,
    scratch: &mut Vec<Segment<'a>>,
    placeholders: &mut Vec<Placeholder>,
    re: &Regex,
    token_prefix: &str,
) {
    apply_rule_to_segments(
        segments,
        scratch,
        placeholders,
        token_prefix,
        |text, cursor| {
            let mat = re.find_at(text, cursor)?;
            Some((mat.start(), mat.end(), mat.as_str().to_owned()))
        },
    );
}

fn apply_term_regex_rule<'a>(
    segments: &mut Vec<Segment<'a>>,
    scratch: &mut Vec<Segment<'a>>,
    placeholders: &mut Vec<Placeholder>,
    re: &Regex,
    glossary: &Glossary,
    token_prefix: &str,
) {
    apply_rule_to_segments(
        segments,
        scratch,
        placeholders,
        token_prefix,
        |text, cursor| {
            let mat = re.find_at(text, cursor)?;
            let matched = mat.as_str();
            let replacement = glossary
                .lookup_term_override(matched)
                .map_or_else(|| matched.to_owned(), str::to_owned);
            Some((mat.start(), mat.end(), replacement))
        },
    );
}

fn apply_glossary_rules<'a>(
    segments: &mut Vec<Segment<'a>>,
    scratch: &mut Vec<Segment<'a>>,
    placeholders: &mut Vec<Placeholder>,
    glossary: &Glossary,
    token_prefix: &str,
) {
    if let Some(re) = glossary.terms_regex() {
        apply_term_regex_rule(segments, scratch, placeholders, re, glossary, token_prefix);
    } else {
        for (src, dst) in glossary.terms() {
            apply_term_rule(
                segments,
                scratch,
                placeholders,
                src,
                TermMode::Override(dst),
                token_prefix,
            );
        }
    }
    if let Some(re) = glossary.dnt_regex() {
        apply_regex_rule(segments, scratch, placeholders, re, token_prefix);
    } else {
        for term in glossary.do_not_translate() {
            apply_term_rule(
                segments,
                scratch,
                placeholders,
                term,
                TermMode::PreserveMatched,
                token_prefix,
            );
        }
    }
}

fn apply_term_rule<'a>(
    segments: &mut Vec<Segment<'a>>,
    scratch: &mut Vec<Segment<'a>>,
    placeholders: &mut Vec<Placeholder>,
    term: &str,
    mode: TermMode<'_>,
    token_prefix: &str,
) {
    apply_rule_to_segments(
        segments,
        scratch,
        placeholders,
        token_prefix,
        |text, cursor| {
            let (start, end) = find_term_span(text, term, cursor)?;
            let replacement = match mode {
                TermMode::Override(dst) => dst.to_owned(),
                TermMode::PreserveMatched => text[start..end].to_owned(),
            };
            Some((start, end, replacement))
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_token_parts_handles_multibyte_utf8_without_panicking() {
        assert_eq!(
            split_token_parts("__RST12__"),
            Some(("RST", "12")),
            "standard ASCII token splits into prefix and digits"
        );
        assert_eq!(
            split_token_parts("__令牌42__"),
            Some(("令牌", "42")),
            "multi-byte UTF-8 prefix before digits must split on char boundary"
        );
        assert_eq!(
            split_token_parts("__🚀9__"),
            Some(("🚀", "9")),
            "4-byte emoji prefix before digits must split on char boundary"
        );
        assert_eq!(
            split_token_parts("__123__"),
            None,
            "token without prefix returns None"
        );
        assert_eq!(
            split_token_parts("__RST__"),
            None,
            "token without digits returns None"
        );
    }

    #[test]
    fn encode_html_fragment_handles_fast_path_lf_and_crlf() {
        assert_eq!(
            encode_html_fragment("hello <world> & friends"),
            "hello &lt;world&gt; &amp; friends",
            "single-line fast path escapes HTML entities without adding <br>"
        );
        assert_eq!(
            encode_html_fragment("a\nb"),
            "a<br>b",
            "LF newline maps to <br>"
        );
        assert_eq!(
            encode_html_fragment("a\r\nb\nc"),
            "a<br>b<br>c",
            "CRLF normalizes to LF before <br> encoding so newlines never double"
        );
    }

    #[test]
    fn protect_handles_multi_backtick_inline_code_and_zero_alloc_html_fast_paths() {
        let glossary = Glossary::from_config(&rstrans_protocol::config::GlossaryConfig::default());
        let input = "Use `` `Arc<T>` `` and ``**bold**`` with `single` code.";
        let protected = protect(input, ProtectionStyle::OpaqueToken, &glossary);
        assert_eq!(
            protected.placeholders.len(),
            3,
            "expected 3 inline code placeholders"
        );
        assert_eq!(
            protected.placeholders[0].original, "`` `Arc<T>` ``",
            "double-backtick span with nested single backtick"
        );
        assert_eq!(
            protected.placeholders[1].original, "``**bold**``",
            "double-backtick span"
        );
        assert_eq!(
            protected.placeholders[2].original, "`single`",
            "single-backtick span"
        );

        let restored = restore(&protected, &protected.masked);
        assert_eq!(restored.text, input, "round-trip text must match input");
        assert!(
            restored.missing_tokens.is_empty(),
            "no tokens should be missing after round-trip"
        );

        // Plain prose borrows with zero allocation in both encode and decode fast paths.
        assert!(
            matches!(
                encode_html_fragment("plain text without html or newlines"),
                Cow::Borrowed(_)
            ),
            "plain text encode must borrow without allocating"
        );
        assert!(
            matches!(decode_html_fragment("纯中文普通译文"), Cow::Borrowed(_)),
            "plain text decode must borrow without allocating"
        );
    }

    #[test]
    fn protect_extends_unclosed_fenced_code_block_to_eof() {
        let glossary = Glossary::from_config(&rstrans_protocol::config::GlossaryConfig::default());
        let input = "Intro.\n```rust\nlet x = 1;";
        let protected = protect(input, ProtectionStyle::OpaqueToken, &glossary);
        assert_eq!(protected.placeholders.len(), 1);
        assert_eq!(protected.placeholders[0].original, "```rust\nlet x = 1;");
        let restored = restore(&protected, &protected.masked);
        assert_eq!(restored.text, input);
        assert_eq!(restored.missing_tokens, Vec::<String>::new());
    }

    #[test]
    fn protect_html_span_commonmark_fence_indent_and_url_punct() {
        let glossary = Glossary::from_config(&rstrans_protocol::config::GlossaryConfig {
            enabled: false,
            ..rstrans_protocol::config::GlossaryConfig::default()
        });

        let html_input = "Literal __RST0__ with <T> & `foo<bar>` and https://example.com/a?x=1&y=2";
        let html_protected = protect(html_input, ProtectionStyle::HtmlSpan, &glossary);
        let html_restored = restore(&html_protected, &html_protected.masked);
        assert_eq!(
            html_restored.text, html_input,
            "HtmlSpan must round-trip __RST0__, angle brackets, ampersands, code, and URLs"
        );
        assert_eq!(html_restored.missing_tokens, Vec::<String>::new());

        let fence_input =
            "  ```rust\n  let a = 1;\n      ```\n  let b = 2;\n     ```\nTrailing prose.";
        let fence_protected = protect(fence_input, ProtectionStyle::OpaqueToken, &glossary);
        assert_eq!(
            fence_protected.placeholders.len(),
            1,
            "6-space fence must not close 2-space opener; 5-space fence must close it"
        );
        assert!(
            fence_protected.placeholders[0]
                .original
                .contains("let b = 2;")
                && fence_protected.masked.contains("Trailing prose."),
            "got placeholder={:?}, masked={:?}",
            fence_protected.placeholders[0].original,
            fence_protected.masked
        );

        let url1 = "https://example.com/a'";
        assert_eq!(
            &url1[..trim_url_trailing_punct(url1)],
            "https://example.com/a"
        );
        let url2 = "https://example.com/'a'";
        assert_eq!(&url2[..trim_url_trailing_punct(url2)], url2);
        let url3 = "https://en.wikipedia.org/wiki/Rust_(programming_language)).";
        assert_eq!(
            &url3[..trim_url_trailing_punct(url3)],
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
    }

    #[test]
    fn protect_commonmark_smaller_indent_closing_fence_standalone_cr_and_overflow_token() {
        let glossary = Glossary::from_config(&rstrans_protocol::config::GlossaryConfig {
            enabled: false,
            ..rstrans_protocol::config::GlossaryConfig::default()
        });

        let indented_open = "  ```rust\n  let x = 1;\n```\nTrailing prose.";
        let protected = protect(indented_open, ProtectionStyle::OpaqueToken, &glossary);
        assert_eq!(
            protected.placeholders.len(),
            1,
            "0-space closing fence must close 2-space opening fence"
        );
        assert_eq!(
            protected.placeholders[0].original, "```rust\n  let x = 1;\n```",
            "fenced block should stop at 0-space closing fence"
        );
        assert!(
            protected.masked.contains("Trailing prose."),
            "trailing prose must remain translatable: {:?}",
            protected.masked
        );

        assert_eq!(
            encode_html_fragment("a\rb\r\nc\nd"),
            "a<br>b<br>c<br>d",
            "standalone CR, CRLF, and LF must all encode as <br>"
        );
        let cr_input = "Intro\r```rust\rlet x = 1;\r```";
        let cr_protected = protect(cr_input, ProtectionStyle::HtmlSpan, &glossary);
        assert!(
            cr_protected.masked.contains("Intro<br>"),
            "standalone CR in plain HTML text must encode as <br>: {:?}",
            cr_protected.masked
        );
        let cr_restored = restore(
            &cr_protected,
            "介绍\n<span class=\"notranslate\" translate=\"no\">```rust\nlet x = 1;\n```</span>",
        );
        assert_eq!(
            cr_restored.missing_tokens,
            Vec::<String>::new(),
            "CR-only fenced block must not report missing tokens after upstream LF normalization"
        );
        assert!(
            cr_restored.text.contains("```rust\rlet x = 1;\r```"),
            "CR line endings inside protected code block should be restored: {:?}",
            cr_restored.text
        );

        let huge_token = "__RST999999999999999999999999999999__";
        let manual = ProtectedText {
            masked: format!("Use {huge_token} here"),
            style: ProtectionStyle::OpaqueToken,
            placeholders: vec![Placeholder {
                token: huge_token.to_owned(),
                original: "`x`".to_owned(),
                replacement: "`x`".to_owned(),
            }],
        };
        let overflow_restored = restore(&manual, &format!("使用 {huge_token}"));
        assert_eq!(
            overflow_restored.text, "使用 `x`",
            "overflowing digit index must fall back to linear scan"
        );
        assert_eq!(
            overflow_restored.missing_tokens,
            Vec::<String>::new(),
            "overflowing digit index must be marked seen"
        );
    }

    fn disabled_glossary() -> Glossary {
        Glossary::from_config(&rstrans_protocol::config::GlossaryConfig {
            enabled: false,
            ..rstrans_protocol::config::GlossaryConfig::default()
        })
    }

    #[test]
    fn protect_fenced_code_blocks_backticks_tildes_indent_info_strings_and_eof() {
        let g = disabled_glossary();

        // Backtick fence info string containing a backtick is NOT a valid CommonMark §4.5 fence.
        let bad_info = "```rust `not-fence`\nlet x = 1;\n```";
        let p_bad = protect(bad_info, ProtectionStyle::OpaqueToken, &g);
        assert!(
            p_bad
                .placeholders
                .iter()
                .all(|ph| !ph.original.starts_with("```rust `not-fence`")),
            "backtick inside backtick fence info string must reject fenced code block: {:?}",
            p_bad.placeholders
        );

        // Tilde fence MAY contain backticks or tildes in its info string.
        let tilde_info = "~~~rust `ok` ~~~\nlet a = 1;\n~~~\nAfter tilde.";
        let p_tilde = protect(tilde_info, ProtectionStyle::OpaqueToken, &g);
        assert_eq!(p_tilde.placeholders.len(), 1);
        assert_eq!(
            p_tilde.placeholders[0].original,
            "~~~rust `ok` ~~~\nlet a = 1;\n~~~"
        );
        assert!(p_tilde.masked.contains("After tilde."));

        // Closing fence with trailing text must NOT close the block; longer closing fence DOES close.
        let non_close = "```\nline 1\n``` not-closing\nline 2\n````   \t\nOutside.";
        let p_non = protect(non_close, ProtectionStyle::OpaqueToken, &g);
        assert_eq!(p_non.placeholders.len(), 1);
        assert_eq!(
            p_non.placeholders[0].original,
            "```\nline 1\n``` not-closing\nline 2\n````   \t"
        );
        assert!(p_non.masked.contains("Outside."));

        // 0-3 space indents all match CommonMark closing indent rules; unclosed tilde extends to EOF.
        let unclosed_tilde = "Intro\n   ~~~bash\n   echo hi\n   echo bye";
        let p_unclosed = protect(unclosed_tilde, ProtectionStyle::OpaqueToken, &g);
        assert_eq!(p_unclosed.placeholders.len(), 1);
        assert_eq!(
            p_unclosed.placeholders[0].original,
            "~~~bash\n   echo hi\n   echo bye"
        );
        assert_eq!(
            restore(&p_unclosed, &p_unclosed.masked).text,
            unclosed_tilde
        );
    }

    #[test]
    fn protect_inline_code_unclosed_multiline_empty_and_triple_backticks() {
        let g = disabled_glossary();

        // Unclosed backticks, empty ``, cross-line backticks, and mismatched tick counts must not swallow prose.
        for non_span in [
            "Don't break `unclosed here.",
            "Empty `` ticks stay plain.",
            "Cross `line\nbreak` stays plain.",
            "Mismatched ``double` stays plain.",
        ] {
            let p_unclosed = protect(non_span, ProtectionStyle::OpaqueToken, &g);
            assert_eq!(
                p_unclosed.placeholders,
                Vec::<Placeholder>::new(),
                "expected no inline code span for {non_span:?}"
            );
            assert_eq!(p_unclosed.masked, non_span);
        }

        // Triple-backtick inline span containing double and single backticks on one line.
        let triple = "Inline ```a ``b`` `c` d``` and `end`.";
        let p_triple = protect(triple, ProtectionStyle::OpaqueToken, &g);
        assert_eq!(p_triple.placeholders.len(), 2);
        assert_eq!(p_triple.placeholders[0].original, "```a ``b`` `c` d```");
        assert_eq!(p_triple.placeholders[1].original, "`end`");
        assert_eq!(restore(&p_triple, &p_triple.masked).text, triple);
    }

    #[test]
    fn protect_urls_markdown_links_images_autolinks_and_balanced_brackets() {
        let g = disabled_glossary();

        let input = concat!(
            "Docs: [Rust](https://doc.rust-lang.org/std/vec/struct.Vec.html#method.push), ",
            "![badge](https://img.shields.io/badge/ok-green.svg), ",
            "autolink <https://example.com/a?x=1&y=2>, ",
            "array [https://example.com/arr[0]], ",
            "paren (https://example.com/p(1)_(2))!"
        );
        let p = protect(input, ProtectionStyle::OpaqueToken, &g);
        let originals: Vec<&str> = p
            .placeholders
            .iter()
            .map(|ph| ph.original.as_str())
            .collect();
        assert_eq!(
            originals,
            vec![
                "https://doc.rust-lang.org/std/vec/struct.Vec.html#method.push",
                "https://img.shields.io/badge/ok-green.svg",
                "https://example.com/a?x=1&y=2",
                "https://example.com/arr[0]",
                "https://example.com/p(1)_(2)",
            ]
        );

        let restored = restore(&p, &p.masked);
        assert_eq!(restored.text, input);
        assert_eq!(restored.missing_tokens, Vec::<String>::new());

        // HtmlSpan round-trip preserves Markdown link/autolink punctuation and angle brackets.
        let p_html = protect(input, ProtectionStyle::HtmlSpan, &g);
        let r_html = restore(&p_html, &p_html.masked);
        assert_eq!(r_html.text, input);
        assert_eq!(r_html.missing_tokens, Vec::<String>::new());
    }

    #[test]
    fn protect_format_specifiers_printf_rust_python_js_and_non_matches() {
        let g = disabled_glossary();

        let input = concat!(
            "JS: ${user.name} ${API_URL-1} | ",
            "Rust/Py: {} {0} {name} {:?} {:#?} {val!r} {x!s:>10.2f} | ",
            "C/Go: %1$s %2$08.2f %+d %#x %hhd %lld %zd %td %jd %Lf %*.*f %v %+v %q %%foo"
        );
        let p = protect(input, ProtectionStyle::OpaqueToken, &g);
        let originals: Vec<&str> = p
            .placeholders
            .iter()
            .map(|ph| ph.original.as_str())
            .collect();
        assert_eq!(
            originals,
            vec![
                "${user.name}",
                "${API_URL-1}",
                "{}",
                "{0}",
                "{name}",
                "{:?}",
                "{:#?}",
                "{val!r}",
                "{x!s:>10.2f}",
                "%1$s",
                "%2$08.2f",
                "%+d",
                "%#x",
                "%hhd",
                "%lld",
                "%zd",
                "%td",
                "%jd",
                "%Lf",
                "%*.*f",
                "%v",
                "%+v",
                "%q",
                "%%",
            ]
        );
        let restored = restore(&p, &p.masked);
        assert_eq!(restored.text, input);
        assert_eq!(restored.missing_tokens, Vec::<String>::new());

        // Multiline braces and bare printf before letters must not be masked.
        let non_match = "multiline {foo\nbar} and 75% complete %status";
        let p_none = protect(non_match, ProtectionStyle::OpaqueToken, &g);
        assert_eq!(p_none.placeholders, Vec::<Placeholder>::new());
    }

    #[test]
    fn protect_does_not_double_mask_code_urls_or_glossary_terms_inside_code() {
        let mut terms = std::collections::BTreeMap::new();
        terms.insert("daemon".to_owned(), "守护进程".to_owned());
        let g = Glossary::from_config(&rstrans_protocol::config::GlossaryConfig {
            enabled: true,
            use_builtin_tech_terms: true,
            do_not_translate: vec!["Rust".to_owned()],
            terms,
        });

        let input = concat!(
            "Code `daemon https://example.com %s {x}` and fenced:\n",
            "```rust\n// daemon https://example.com %d ${HOME}\n```\n",
            "Prose daemon in Rust."
        );
        let p = protect(input, ProtectionStyle::OpaqueToken, &g);
        assert_eq!(p.placeholders.len(), 4);
        assert_eq!(
            p.placeholders[0].original,
            "```rust\n// daemon https://example.com %d ${HOME}\n```"
        );
        assert_eq!(p.placeholders[0].replacement, p.placeholders[0].original);
        assert_eq!(
            p.placeholders[1].original,
            "`daemon https://example.com %s {x}`"
        );
        assert_eq!(p.placeholders[1].replacement, p.placeholders[1].original);
        assert_eq!(p.placeholders[2].original, "daemon");
        assert_eq!(p.placeholders[2].replacement, "守护进程");
        assert_eq!(p.placeholders[3].original, "Rust");
        assert_eq!(p.placeholders[3].replacement, "Rust");

        let restored = restore(&p, &p.masked);
        assert!(
            restored
                .text
                .contains("`daemon https://example.com %s {x}`")
        );
        assert!(restored.text.contains("Prose 守护进程 in Rust."));
        assert_eq!(restored.missing_tokens, Vec::<String>::new());
    }

    #[test]
    fn restore_opaque_handles_mt_mutations_case_ws_duplication_reordering_and_drops() {
        let g = disabled_glossary();
        let input = "Use `alpha` with `beta` and `gamma`";
        let p = protect(input, ProtectionStyle::OpaqueToken, &g);
        assert_eq!(p.placeholders.len(), 3);

        // MT mutates case, inserts tabs/NBSP/newlines, reorders, duplicates token 0, drops token 2.
        let mutated = "先用 __\tRst\u{00A0}1__ 再用 __rst 0__ 与 __RST0__ 完成";
        let r = restore(&p, mutated);
        assert_eq!(r.text, "先用 `beta` 再用 `alpha` 与 `alpha` 完成");
        assert_eq!(r.missing_tokens, vec!["__RST2__".to_owned()]);

        // Non-cascading: replacement containing another token text must NOT be re-expanded!
        let cascade_input = "Literal `__RST1__` and `real`";
        let p_cas = protect(cascade_input, ProtectionStyle::OpaqueToken, &g);
        let r_cas = restore(&p_cas, &p_cas.masked);
        assert_eq!(r_cas.text, cascade_input);
        assert_eq!(r_cas.missing_tokens, Vec::<String>::new());

        // Zero-placeholder OpaqueToken fast path returns translated text verbatim.
        let plain = protect("plain text", ProtectionStyle::OpaqueToken, &g);
        assert_eq!(plain.placeholders, Vec::<Placeholder>::new());
        let r_plain = restore(&plain, "纯文本");
        assert_eq!(r_plain.text, "纯文本");
        assert_eq!(r_plain.missing_tokens, Vec::<String>::new());
    }

    #[test]
    fn restore_opaque_mixed_prefix_fallback_and_collision_prefix_escalation() {
        // Mixed-prefix ProtectedText triggers match_any_token and longest-match disambiguation.
        let manual = ProtectedText {
            masked: "__A0__ __AA0__ __INVALID__".to_owned(),
            style: ProtectionStyle::OpaqueToken,
            placeholders: vec![
                Placeholder {
                    token: "__A0__".to_owned(),
                    original: "`a`".to_owned(),
                    replacement: "`a`".to_owned(),
                },
                Placeholder {
                    token: "__AA0__".to_owned(),
                    original: "`aa`".to_owned(),
                    replacement: "`aa`".to_owned(),
                },
                Placeholder {
                    token: "malformed".to_owned(),
                    original: "x".to_owned(),
                    replacement: "x".to_owned(),
                },
            ],
        };
        let r = restore(&manual, "got __ a 0 __ and __ aa 0 __!");
        assert_eq!(r.text, "got `a` and `aa`!");
        assert_eq!(r.missing_tokens, vec!["malformed".to_owned()]);

        // Source + glossary target containing __RST and __RSTX forces escalation to __RSTXX.
        let mut terms = std::collections::BTreeMap::new();
        terms.insert("marker".to_owned(), "__RSTX0__".to_owned());
        let g = Glossary::from_config(&rstrans_protocol::config::GlossaryConfig {
            enabled: true,
            use_builtin_tech_terms: false,
            do_not_translate: Vec::new(),
            terms,
        });
        let p = protect("Keep __RST0__ and marker", ProtectionStyle::OpaqueToken, &g);
        assert_eq!(p.placeholders.len(), 1);
        assert_eq!(p.placeholders[0].token, "__RSTXX0__");
        let restored = restore(&p, &p.masked);
        assert_eq!(restored.text, "Keep __RST0__ and __RSTX0__");
        assert_eq!(restored.missing_tokens, Vec::<String>::new());
    }

    #[test]
    fn html_span_handles_multiline_eols_case_insensitive_tags_and_missing_detection() {
        let mut terms = std::collections::BTreeMap::new();
        terms.insert("daemon".to_owned(), "守护进程".to_owned());
        let g = Glossary::from_config(&rstrans_protocol::config::GlossaryConfig {
            enabled: true,
            use_builtin_tech_terms: false,
            do_not_translate: Vec::new(),
            terms,
        });

        let input = "Line1\r\nLine2\rLine3 <div>tag</div> @param `arg` daemon";
        let p = protect(input, ProtectionStyle::HtmlSpan, &g);
        assert!(p.masked.contains("&lt;div&gt;tag&lt;/div&gt;"));
        assert!(p.masked.contains("<br>"));

        // Uppercase <SPAN>, single-quoted translate='no', <BR/>, and original-text fallback check.
        let translated = concat!(
            "行1<BR/>行2<br />行3 &lt;div&gt;tag&lt;/div&gt; @param ",
            "<SPAN CLASS='notranslate'>`arg`</SPAN> ",
            "<span translate='no'>daemon</span>"
        );
        let r = restore(&p, translated);
        assert_eq!(r.text, "行1\n行2\n行3 <div>tag</div> @param `arg` daemon");
        assert_eq!(
            r.missing_tokens,
            Vec::<String>::new(),
            "MT echoing original term should satisfy HtmlSpan presence check"
        );

        // Dropped protected span must report ph.original in missing_tokens.
        let dropped = restore(&p, "全部丢失");
        assert_eq!(
            dropped.missing_tokens,
            vec!["`arg`".to_owned(), "daemon".to_owned()]
        );
    }

    #[test]
    fn apply_term_rule_fallback_path_matches_overrides_and_dnt() {
        let mut segments = vec![Segment::Plain("Start daemon and RsTrans now")];
        let mut scratch = Vec::new();
        let mut placeholders = Vec::new();
        apply_term_rule(
            &mut segments,
            &mut scratch,
            &mut placeholders,
            "daemon",
            TermMode::Override("守护进程"),
            "__RST",
        );
        apply_term_rule(
            &mut segments,
            &mut scratch,
            &mut placeholders,
            "rstrans",
            TermMode::PreserveMatched,
            "__RST",
        );
        assert_eq!(placeholders.len(), 2);
        assert_eq!(placeholders[0].original, "daemon");
        assert_eq!(placeholders[0].replacement, "守护进程");
        assert_eq!(placeholders[1].original, "RsTrans");
        assert_eq!(placeholders[1].replacement, "RsTrans");
    }

    #[test]
    fn round_trip_invariant_doxygen_html_markdown_and_format_specs_both_styles() {
        let g = Glossary::from_config(&rstrans_protocol::config::GlossaryConfig {
            enabled: true,
            use_builtin_tech_terms: true,
            do_not_translate: vec!["MyEngine".to_owned()],
            terms: std::collections::BTreeMap::new(),
        });
        let doc = concat!(
            "@tparam T Element type for `Vec<T>`\n",
            "@param[in] count Number of items (%zu, {count})\n",
            "\\returns <code>bool</code> via [spec](https://example.com/spec#a(1))\n",
            "@see MyEngine and Rust\n",
            "```rust\nlet v = vec![1, 2, 3];\n```"
        );
        for style in [ProtectionStyle::OpaqueToken, ProtectionStyle::HtmlSpan] {
            let p = protect(doc, style, &g);
            let r = restore(&p, &p.masked);
            assert_eq!(r.text, doc, "round-trip failed for style {style:?}");
            assert_eq!(
                r.missing_tokens,
                Vec::<String>::new(),
                "missing tokens for style {style:?}"
            );
        }
    }
}
