//! Standalone LSP feature handlers (`hover`, `inlayHint`, `codeLens`).

pub mod code_lens;
pub(crate) mod hover;
pub(crate) mod inlay_hint;

use std::borrow::Cow;
use std::ops::Range as ByteRange;

use rstrans_engine::TranslationEngine;
use rstrans_engine::pipeline::{
    BatchTranslateItem, BatchTranslateRequest, PartialBatchOutcome, SkipTargetLang,
};
use rstrans_engine::providers::TranslateMode;
pub(crate) use rstrans_extract::split_lines_all_eols;
use rstrans_protocol::config::HoverDisplayMode;
use tokio_util::sync::CancellationToken;
use unicode_width::UnicodeWidthChar;

use crate::config::ZedConfig;

/// Build a standard [`BatchTranslateRequest`] honoring the active `skip_if_target_lang` policy.
pub(crate) fn standard_batch_request(
    items: Vec<String>,
    config: &ZedConfig,
) -> BatchTranslateRequest {
    BatchTranslateRequest {
        items,
        source_lang: None,
        target_lang: None,
        skip_target_lang: SkipTargetLang::from(config.languages.skip_if_target_lang),
        mode: TranslateMode::Standard,
    }
}

/// Execute `translate_batch_partial`, returning `None` on fatal errors and preserving cached
/// or in-call translated items on upstream rate limits (`429`).
pub(crate) async fn translate_batch_partial_items(
    engine: &TranslationEngine,
    texts: Vec<String>,
    config: &ZedConfig,
    cancel: CancellationToken,
    feature: &'static str,
) -> Option<Vec<Option<BatchTranslateItem>>> {
    let req = standard_batch_request(texts, config);
    match engine.translate_batch_partial(req, cancel).await {
        Ok(PartialBatchOutcome::Complete(batch)) => {
            Some(batch.items.into_iter().map(Some).collect())
        }
        Ok(PartialBatchOutcome::RateLimited {
            next_retry_after_secs,
            items,
            cache_hits,
            skipped_count,
        }) => {
            tracing::debug!(
                feature,
                next_retry_after_secs,
                cache_hits,
                skipped_count,
                "batch rate-limited; emitting available entries only"
            );
            Some(items)
        }
        Err(err) => {
            tracing::debug!(feature, error = %err, "translation skipped/failed");
            None
        }
    }
}

/// Return `true` when `s` ends with an odd number of backslashes (`CommonMark` hard break).
pub(crate) fn has_backslash_hard_break(s: &str) -> bool {
    s.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

/// Format a translated hover body relative to the original text according to `mode`.
pub(crate) fn format_hover_markdown(
    original: &str,
    translated: Cow<'_, str>,
    mode: HoverDisplayMode,
) -> String {
    match mode {
        HoverDisplayMode::Replace => translated.into_owned(),
        HoverDisplayMode::AppendBelow => format!("{original}\n\n---\n\n{translated}"),
        HoverDisplayMode::PrependAbove => format!("{translated}\n\n---\n\n{original}"),
    }
}

fn char_display_width(ch: char) -> usize {
    if matches!(ch, '\u{1F3FB}'..='\u{1F3FF}') {
        0
    } else {
        UnicodeWidthChar::width(ch).unwrap_or(0)
    }
}

/// Collapse multiline text to a single line and truncate cleanly by terminal display columns
/// (CJK characters count as 2 columns), appending `…` only when the text exceeds `max_cols`.
///
/// Normalizes `\t` to a single space and avoids splitting combining marks or ZWJ sequences.
pub(crate) fn truncate_single_line(text: &str, max_cols: usize) -> String {
    let unlimited = max_cols == 0;
    let effective_max = if unlimited {
        usize::MAX
    } else {
        max_cols.max(8)
    };
    let ellipsis_limit = effective_max.saturating_sub(1);
    let cap = if unlimited {
        text.len()
    } else {
        text.len().min(effective_max.saturating_mul(4))
    };
    let mut out = String::with_capacity(cap);
    let mut width = 0_usize;
    let mut need_space = false;
    let mut prev_was_zwj = false;
    let mut last_ellipsis_end = 0_usize;

    for line in split_lines_all_eols(text)
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        if need_space {
            if !unlimited && width.saturating_add(1) > effective_max {
                out.truncate(last_ellipsis_end);
                trim_trailing_whitespace(&mut out);
                out.push('…');
                return out;
            }
            out.push(' ');
            width += 1;
            prev_was_zwj = false;
            if width <= ellipsis_limit {
                last_ellipsis_end = out.len();
            }
        }
        for ch in line.chars() {
            let normalized_ch = if ch == '\t' { ' ' } else { ch };
            let ch_width = if prev_was_zwj {
                // ZWJ-joined emoji sequence shares the base glyph width in terminals.
                0
            } else {
                char_display_width(normalized_ch)
            };

            if !unlimited && width.saturating_add(ch_width) > effective_max {
                out.truncate(last_ellipsis_end);
                trim_trailing_whitespace(&mut out);
                out.push('…');
                return out;
            }
            out.push(normalized_ch);
            width += ch_width;
            prev_was_zwj = normalized_ch == '\u{200D}';
            if !prev_was_zwj && width <= ellipsis_limit {
                last_ellipsis_end = out.len();
            }
        }
        need_space = true;
    }

    out
}

fn trim_trailing_whitespace(buf: &mut String) {
    let trimmed = buf.trim_end().len();
    buf.truncate(trimmed);
}

/// Wrap translated text into at most `max_lines` lines using `max_cols` as the wrap width
/// (`0` disables column wrapping and only splits on explicit newlines), keeping the complete
/// remaining text on the final line without appending `…`.
pub(crate) fn wrap_to_lines_full(text: &str, max_cols: usize, max_lines: usize) -> Vec<String> {
    if max_lines == 0 {
        return Vec::new();
    }
    if max_lines == 1 {
        let single = truncate_single_line(text, 0);
        return if single.is_empty() {
            Vec::new()
        } else {
            vec![single]
        };
    }

    let wrap_width = if max_cols == 0 {
        usize::MAX
    } else {
        max_cols.max(12)
    };
    let mut lines: Vec<String> = Vec::with_capacity(max_lines.min(64));
    let mut current = String::new();
    let mut current_width = 0_usize;
    let mut overflow_started = false;

    for raw_line in split_lines_all_eols(text) {
        let trimmed = raw_line.trim();
        if !current.is_empty() {
            if lines.len() + 1 < max_lines {
                trim_trailing_whitespace(&mut current);
                lines.push(std::mem::take(&mut current));
                current_width = 0;
                if lines.len() + 1 >= max_lines {
                    overflow_started = true;
                }
            } else {
                overflow_started = true;
            }
        }
        if trimmed.is_empty() {
            continue;
        }
        if overflow_started && !current.is_empty() {
            current.push(' ');
            current_width += 1;
        }

        let mut prev_zwj = false;
        for ch in trimmed.chars() {
            let normalized_ch = if ch == '\t' { ' ' } else { ch };
            if current_width == 0 && normalized_ch.is_whitespace() {
                continue;
            }
            let ch_width = if prev_zwj {
                0
            } else {
                char_display_width(normalized_ch)
            };

            if !overflow_started
                && current_width > 0
                && current_width.saturating_add(ch_width) > wrap_width
            {
                trim_trailing_whitespace(&mut current);
                lines.push(std::mem::take(&mut current));
                current_width = 0;
                if lines.len() + 1 >= max_lines {
                    overflow_started = true;
                }
                if normalized_ch.is_whitespace() {
                    continue;
                }
            }
            current.push(normalized_ch);
            current_width += ch_width;
            prev_zwj = normalized_ch == '\u{200D}';
        }
    }
    if !current.is_empty() {
        trim_trailing_whitespace(&mut current);
        lines.push(current);
    }
    lines
}

/// Strip up to `max_depth` `CommonMark` §5.1 blockquote markers from `line`, allowing `0..=3`
/// leading spaces before each `>` and an optional single space after `>`.
///
/// Returns `(prefix, rest, depth)` where `prefix` and `rest` partition `line`.
pub(crate) fn strip_blockquote_markers(line: &str, max_depth: usize) -> (&str, &str, usize) {
    let bytes = line.as_bytes();
    let mut i = 0_usize;
    let mut depth = 0_usize;
    while i < bytes.len() && depth < max_depth {
        let mut j = i;
        let mut spaces = 0_usize;
        while j < bytes.len() && bytes[j] == b' ' && spaces < 3 {
            j += 1;
            spaces += 1;
        }
        if bytes.get(j) == Some(&b'>') {
            depth += 1;
            i = j + 1;
            if bytes.get(i) == Some(&b' ') {
                i += 1;
            }
        } else {
            break;
        }
    }
    (&line[..i], &line[i..], depth)
}

fn strip_n_blockquote_markers(line: &str, required_depth: usize) -> Option<&str> {
    let (_, rest, depth) = strip_blockquote_markers(line, required_depth);
    (depth == required_depth).then_some(rest)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FenceScope {
    TopLevel,
    Blockquote(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FenceStep {
    Outside,
    Opened,
    Inside,
    Closed,
}

#[derive(Clone, Copy, Default)]
struct FenceState {
    active: Option<(char, usize, FenceScope)>,
}

fn opening_fence_with_scope(line: &str) -> Option<(char, usize, FenceScope)> {
    if let Some((fc, len)) = opening_fence(line) {
        return Some((fc, len, FenceScope::TopLevel));
    }
    let (_, rest, depth) = strip_blockquote_markers(line, usize::MAX);
    if depth > 0
        && let Some((fc, len)) = opening_fence(rest)
    {
        return Some((fc, len, FenceScope::Blockquote(depth)));
    }
    None
}

impl FenceState {
    fn step(&mut self, line: &str) -> FenceStep {
        if let Some((fc, min_len, scope)) = self.active {
            match scope {
                FenceScope::TopLevel => {
                    if is_closing_fence(line, fc, min_len) {
                        self.active = None;
                        return FenceStep::Closed;
                    }
                    return FenceStep::Inside;
                }
                FenceScope::Blockquote(depth) => {
                    if let Some(inner) = strip_n_blockquote_markers(line, depth) {
                        if is_closing_fence(inner, fc, min_len) {
                            self.active = None;
                            return FenceStep::Closed;
                        }
                        return FenceStep::Inside;
                    }
                    self.active = None;
                }
            }
        }
        if let Some(opened) = opening_fence_with_scope(line) {
            self.active = Some(opened);
            FenceStep::Opened
        } else {
            FenceStep::Outside
        }
    }
}

/// Parse a `CommonMark` §4.5 opening code fence (0..=3 leading spaces, 3+ `` ` `` or `~`).
/// Backtick fences forbid `` ` `` in the info string.
pub(crate) fn opening_fence(line: &str) -> Option<(char, usize)> {
    let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces >= 4 {
        return None;
    }
    let rest = &line[leading_spaces..];
    let first = rest.as_bytes().first()?;
    if *first != b'`' && *first != b'~' {
        return None;
    }
    let len = rest.bytes().take_while(|&b| b == *first).count();
    if len < 3 {
        return None;
    }
    let info = &rest[len..];
    if *first == b'`' && info.contains('`') {
        return None;
    }
    Some((char::from(*first), len))
}

/// Check whether `line` closes an open `CommonMark` §4.5 code fence (`0..=3` leading spaces,
/// at least `min_len` of `fence_char`, followed only by spaces or tabs).
pub(crate) fn is_closing_fence(line: &str, fence_char: char, min_len: usize) -> bool {
    let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces >= 4 {
        return false;
    }
    let rest = &line[leading_spaces..];
    let fence_byte = if fence_char == '`' { b'`' } else { b'~' };
    let len = rest.bytes().take_while(|&b| b == fence_byte).count();
    len >= min_len && rest[len..].bytes().all(|b| b == b' ' || b == b'\t')
}

/// Split a `CommonMark` §4.2 ATX heading prefix (1..=6 `#` followed by space/tab or end-of-line).
pub(crate) fn split_heading_prefix(trimmed: &str) -> Option<(&str, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let after = &trimmed[hashes..];
    if after.is_empty() {
        return Some((&trimmed[..hashes], ""));
    }
    if after.starts_with([' ', '\t']) {
        return Some((&trimmed[..hashes], after.trim_start_matches([' ', '\t'])));
    }
    None
}

fn ends_with_abbrev(tail: &str, abbrev: &str) -> bool {
    tail.strip_suffix(abbrev).is_some_and(|before| {
        before
            .chars()
            .next_back()
            .is_none_or(|ch| !ch.is_alphabetic())
    })
}

/// Returns `true` when `trimmed` ends with a `CommonMark` backslash hard break or
/// sentence/clause-terminating punctuation (excluding common Latin abbreviations like `e.g.`,
/// `i.e.`, `etc.`, `vs.`), indicating an intentional hard line break rather than an 80-column
/// soft wrap.
fn ends_with_hard_line_break(trimmed: &str) -> bool {
    if has_backslash_hard_break(trimmed) {
        return true;
    }
    let lower_tail = trimmed.trim_end_matches(['"', '\'', ')', ']', '”', '’', '）', '》', '」']);
    if ["e.g.", "i.e.", "etc.", "vs.", "E.g.", "I.e."]
        .iter()
        .any(|abbrev| ends_with_abbrev(lower_tail, abbrev))
    {
        return false;
    }
    lower_tail.chars().next_back().is_some_and(|ch| {
        matches!(
            ch,
            '.' | '!' | '?' | ':' | ';' | '。' | '！' | '？' | '：' | '；'
        )
    })
}

fn push_line_sep(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

/// Unwrap soft single newlines inside 80-column wrapped comment paragraphs while preserving
/// blank-line paragraph breaks, sentence-ending hard breaks, headings, list items, blockquotes,
/// and top-level or blockquote-scoped fenced code blocks.
fn unwrap_comment_soft_newlines(text: &str) -> Cow<'_, str> {
    if !text.contains(['\n', '\r']) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut fence = FenceState::default();
    let mut in_para = false;
    let mut prev_hard_break = false;

    for line in split_lines_all_eols(text) {
        match fence.step(line) {
            FenceStep::Opened => {
                push_line_sep(&mut out);
                out.push_str(line);
                in_para = false;
                prev_hard_break = false;
                continue;
            }
            FenceStep::Inside | FenceStep::Closed => {
                out.push('\n');
                out.push_str(line);
                in_para = false;
                prev_hard_break = false;
                continue;
            }
            FenceStep::Outside => {}
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !out.is_empty() && !out.ends_with("\n\n") {
                if out.ends_with('\n') {
                    out.push('\n');
                } else {
                    out.push_str("\n\n");
                }
            }
            in_para = false;
            prev_hard_break = false;
            continue;
        }
        if split_heading_prefix(trimmed).is_some() {
            push_line_sep(&mut out);
            out.push_str(trimmed);
            in_para = false;
            prev_hard_break = false;
            continue;
        }
        if trimmed == ">" {
            push_line_sep(&mut out);
            out.push('>');
            in_para = false;
            prev_hard_break = false;
            continue;
        }
        let starts_block = trimmed.starts_with("- ")
            || trimmed.starts_with("* ")
            || trimmed.starts_with("+ ")
            || trimmed.starts_with("> ")
            || ordered_list_prefix_len(trimmed).is_some()
            || split_doxygen_tag_prefix(trimmed).is_some();
        if starts_block {
            push_line_sep(&mut out);
            out.push_str(trimmed);
            in_para = true;
            prev_hard_break = ends_with_hard_line_break(trimmed);
            continue;
        }
        if in_para && !prev_hard_break {
            out.push(' ');
            out.push_str(trimmed);
        } else {
            push_line_sep(&mut out);
            out.push_str(trimmed);
            in_para = true;
        }
        prev_hard_break = ends_with_hard_line_break(trimmed);
    }

    out.truncate(out.trim_end_matches('\n').len());
    if out == text {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(out)
    }
}

/// Split a Doxygen / `JSDoc` / Javadoc tag line (e.g. `@brief ...`, `\@brief ...`,
/// `@param __t ...`, `\@param \_\_t ...`, `@param[in,out] buf ...`, `@return ...`,
/// `@since C++11`, `\brief ...`, `\\brief ...`) into a verbatim tag prefix (including
/// the parameter/symbol identifier for `@param`/`@tparam`/`@retval`/`@throw`/`@throws`/
/// `@exception`) and the remaining translatable prose body.
pub(crate) fn split_doxygen_tag_prefix(line: &str) -> Option<(&str, &str)> {
    let leading_ws = line.len() - line.trim_start_matches([' ', '\t']).len();
    let trimmed = &line[leading_ws..];
    let sigil_len = if trimmed.starts_with("\\@") || trimmed.starts_with("\\\\") {
        2
    } else if trimmed.starts_with('@') || trimmed.starts_with('\\') {
        1
    } else {
        return None;
    };
    let after_sigil = &trimmed[sigil_len..];
    let tag_len = after_sigil
        .bytes()
        .take_while(u8::is_ascii_alphabetic)
        .count();
    if tag_len < 2 {
        return None;
    }
    let tag_name = &after_sigil[..tag_len];
    let mut cursor = sigil_len + tag_len;
    // Optional Doxygen direction qualifier restricted to `@param[in]`, `@param[in,out]`.
    if tag_name.eq_ignore_ascii_case("param")
        && trimmed.as_bytes().get(cursor) == Some(&b'[')
        && let Some(close_rel) = trimmed[cursor + 1..].find(']')
    {
        let inner = &trimmed[cursor + 1..cursor + 1 + close_rel];
        let valid_dir = !inner.is_empty()
            && inner.len() <= 16
            && inner
                .bytes()
                .all(|b| b.is_ascii_alphabetic() || b == b',' || b == b' ');
        if valid_dir {
            cursor += close_rel + 2;
        }
    }
    // Must be followed by whitespace or end-of-line (avoid matching `@foo.bar` / email addresses).
    if let Some(&next_byte) = trimmed.as_bytes().get(cursor) {
        if next_byte != b' ' && next_byte != b'\t' {
            return None;
        }
    } else {
        return Some((line, &line[line.len()..]));
    }
    let ws_after_tag = trimmed[cursor..]
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    cursor += ws_after_tag;

    // Skip balanced JSDoc `{ ... }` type annotations before identifier/description.
    let takes_jsdoc_type = [
        "param",
        "returns",
        "return",
        "type",
        "throws",
        "throw",
        "exception",
        "typedef",
    ]
    .iter()
    .any(|kw| tag_name.eq_ignore_ascii_case(kw));
    if takes_jsdoc_type && trimmed.as_bytes().get(cursor) == Some(&b'{') {
        let mut depth = 0_usize;
        let mut end = None;
        for (off, ch) in trimmed[cursor..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(cursor + off + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        if let Some(after_type) = end {
            let ws = trimmed[after_type..]
                .bytes()
                .take_while(|&b| b == b' ' || b == b'\t')
                .count();
            cursor = after_type + ws;
        }
    }

    // Keep the identifier token verbatim for tags whose first argument is a symbol/value name.
    let takes_ident_arg = ["param", "tparam", "retval", "throw", "throws", "exception"]
        .iter()
        .any(|kw| tag_name.eq_ignore_ascii_case(kw));
    if takes_ident_arg && cursor < trimmed.len() {
        let ident_len = trimmed[cursor..]
            .bytes()
            .take_while(|&b| b != b' ' && b != b'\t')
            .count();
        let after_ident = cursor + ident_len;
        let ws_after_ident = trimmed[after_ident..]
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .count();
        cursor = after_ident + ws_after_ident;
    }

    let prefix_end = leading_ws + cursor;
    Some((&line[..prefix_end], line[prefix_end..].trim()))
}

/// Controls whether multi-line comments are split per line into separate batch items.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineSplitMode {
    /// Split multi-line comments line-by-line (and always split Doxygen tag lines).
    PerLine,
    /// Keep non-Doxygen blocks as a single item; split only when Doxygen tag lines are present.
    DoxygenOnly,
    /// Split multi-line string literals line-by-line without interpreting Doxygen tag prefixes.
    VerbatimLines,
}

/// Zero-allocation byte-range slice descriptor referencing a normalized comment string.
pub(crate) enum LineSpec {
    /// A translatable line with optional verbatim prefix (such as a Doxygen tag).
    Translatable {
        prefix: ByteRange<usize>,
        body: ByteRange<usize>,
        has_batch_item: bool,
    },
    /// A verbatim line (such as a fenced code block line) excluded from translation.
    Verbatim(ByteRange<usize>),
    /// An empty line inside a fenced code block, preserved verbatim.
    VerbatimBlank,
}

fn subslice_range(base: &str, sub: &str) -> ByteRange<usize> {
    if sub.is_empty() {
        return 0..0;
    }
    let base_start = base.as_ptr().addr();
    let sub_start = sub.as_ptr().addr();
    debug_assert!(
        sub_start >= base_start && (sub_start - base_start) + sub.len() <= base.len(),
        "subslice must lie within base string"
    );
    let start = sub_start.saturating_sub(base_start);
    let end = (start + sub.len()).min(base.len());
    start..end
}

/// Convert single `\n` line breaks into `CommonMark` hard line breaks (`  \n`) while preserving
/// blank paragraph breaks and leaving top-level or blockquote-scoped fenced code blocks untouched.
pub(crate) fn format_markdown_hard_breaks(text: &str) -> Cow<'_, str> {
    if !text.contains(['\n', '\r']) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 16);
    let mut fence = FenceState::default();
    let mut lines = split_lines_all_eols(text).peekable();
    while let Some(line) = lines.next() {
        let next = lines.peek().copied();
        let in_fence = fence.step(line) != FenceStep::Outside;
        out.push_str(line);
        if let Some(next_line) = next {
            let has_backslash_break = has_backslash_hard_break(line);
            if !in_fence
                && !has_backslash_break
                && !line.ends_with("  ")
                && !line.trim().is_empty()
                && !next_line.trim().is_empty()
            {
                out.push_str("  \n");
            } else {
                out.push('\n');
            }
        }
    }
    Cow::Owned(out)
}

/// Trim, soft-unwrap, and split a comment block into [`LineSpec`] descriptors, pushing any
/// translatable payloads onto `texts`.
///
/// Returns `None` when the block is empty or produces no translatable batch items.
pub(crate) fn prepare_comment_block<'a>(
    clean_text: &'a str,
    mode: LineSplitMode,
    texts: &mut Vec<String>,
) -> Option<(Cow<'a, str>, Vec<LineSpec>)> {
    let clean = clean_text.trim();
    if clean.is_empty() {
        return None;
    }
    let orig = unwrap_comment_soft_newlines(clean);
    let texts_before = texts.len();
    let specs = build_line_specs(&orig, mode, texts);
    (texts.len() > texts_before).then_some((orig, specs))
}

/// Split `normalized` into zero-allocation [`LineSpec`] descriptors and append translatable
/// payloads into `texts`, keeping Doxygen tag prefixes (`@brief `, `@param width `,
/// `@throws std::invalid_argument `, etc.) and fenced code blocks verbatim and out of the
/// translation payload.
pub(crate) fn build_line_specs(
    normalized: &str,
    mode: LineSplitMode,
    texts: &mut Vec<String>,
) -> Vec<LineSpec> {
    let parse_doxygen = mode != LineSplitMode::VerbatimLines;
    let has_eol = normalized.contains(['\n', '\r']);
    let should_split = (matches!(mode, LineSplitMode::PerLine | LineSplitMode::VerbatimLines)
        && has_eol)
        || (parse_doxygen
            && split_lines_all_eols(normalized).any(|line| {
                opening_fence_with_scope(line).is_some()
                    || split_doxygen_tag_prefix(line.trim()).is_some()
            }));
    if should_split {
        let mut specs = Vec::new();
        let mut fence = FenceState::default();
        let mut pending_blank = false;
        for line in split_lines_all_eols(normalized) {
            if parse_doxygen {
                match fence.step(line) {
                    FenceStep::Opened => {
                        if pending_blank {
                            specs.push(LineSpec::VerbatimBlank);
                            pending_blank = false;
                        }
                        specs.push(LineSpec::Verbatim(subslice_range(normalized, line)));
                        continue;
                    }
                    FenceStep::Inside | FenceStep::Closed => {
                        if line.is_empty() {
                            specs.push(LineSpec::VerbatimBlank);
                        } else {
                            specs.push(LineSpec::Verbatim(subslice_range(normalized, line)));
                        }
                        continue;
                    }
                    FenceStep::Outside => {}
                }
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                if !specs.is_empty() {
                    pending_blank = true;
                }
                continue;
            }
            if pending_blank {
                specs.push(LineSpec::VerbatimBlank);
                pending_blank = false;
            }
            if parse_doxygen && let Some((prefix, body)) = split_doxygen_tag_prefix(trimmed) {
                let has_body = !body.is_empty();
                if has_body {
                    texts.push(body.to_owned());
                }
                specs.push(LineSpec::Translatable {
                    prefix: subslice_range(normalized, prefix),
                    body: subslice_range(normalized, body),
                    has_batch_item: has_body,
                });
            } else {
                texts.push(trimmed.to_owned());
                specs.push(LineSpec::Translatable {
                    prefix: 0..0,
                    body: subslice_range(normalized, trimmed),
                    has_batch_item: true,
                });
            }
        }
        specs
    } else {
        texts.push(normalized.to_owned());
        vec![LineSpec::Translatable {
            prefix: 0..0,
            body: 0..normalized.len(),
            has_batch_item: true,
        }]
    }
}

/// Reassemble translated batch items for a single comment block, restoring verbatim Doxygen tag
/// prefixes directly into a pre-sized buffer. Always consumes every `has_batch_item` slot in
/// `specs` from `item_iter` so subsequent blocks remain aligned on partial failures.
/// Returns `None` if any item was missing (`None`) or nothing changed.
pub(crate) fn collect_block_translation(
    orig: &str,
    specs: &[LineSpec],
    item_iter: &mut impl Iterator<Item = Option<BatchTranslateItem>>,
) -> Option<String> {
    let mut any_translated = false;
    let mut any_missing = false;
    let mut has_emitted = false;
    let mut merged = String::with_capacity(orig.len());
    for spec in specs {
        match spec {
            LineSpec::VerbatimBlank => {
                if any_missing {
                    continue;
                }
                if has_emitted {
                    merged.push('\n');
                }
                has_emitted = true;
            }
            LineSpec::Verbatim(range) => {
                if any_missing {
                    continue;
                }
                if has_emitted {
                    merged.push('\n');
                }
                merged.push_str(&orig[range.clone()]);
                has_emitted = true;
            }
            LineSpec::Translatable {
                prefix,
                body,
                has_batch_item,
            } => {
                let prefix = &orig[prefix.clone()];
                let orig_body = &orig[body.clone()];
                if *has_batch_item {
                    let Some(Some(item)) = item_iter.next() else {
                        any_missing = true;
                        continue;
                    };
                    if any_missing {
                        continue;
                    }
                    let trimmed = item.text.trim();
                    let translated_body: Cow<'_, str> = if item.skipped || trimmed.is_empty() {
                        Cow::Borrowed(orig_body)
                    } else {
                        let fixed = fix_cjk_markdown_emphasis(trimmed);
                        if fixed.trim() != orig_body.trim() {
                            any_translated = true;
                        }
                        fixed
                    };
                    if prefix.is_empty() && translated_body.is_empty() {
                        continue;
                    }
                    if has_emitted {
                        merged.push('\n');
                    }
                    merged.push_str(prefix);
                    merged.push_str(&translated_body);
                    has_emitted = true;
                } else {
                    if any_missing {
                        continue;
                    }
                    let bare = prefix.trim_end();
                    if bare.is_empty() {
                        continue;
                    }
                    if has_emitted {
                        merged.push('\n');
                    }
                    merged.push_str(bare);
                    has_emitted = true;
                }
            }
        }
    }
    (!any_missing && any_translated && !merged.is_empty()).then_some(merged)
}

/// Return byte length of an ordered list prefix like `1. ` or `2) ` if present.
pub(crate) fn ordered_list_prefix_len(trimmed: &str) -> Option<usize> {
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    (digits > 0
        && trimmed
            .as_bytes()
            .get(digits)
            .is_some_and(|&b| b == b'.' || b == b')')
        && trimmed
            .as_bytes()
            .get(digits + 1)
            .is_some_and(|&b| b == b' ' || b == b'\t'))
    .then_some(digits + 2)
}

/// Skip a `CommonMark` §6.1 inline code span starting at a backtick byte.
///
/// Only returns `Some(end_offset)` when a closing backtick run of the exact same length exists.
pub(crate) fn skip_inline_code_span(bytes: &[u8], pos: usize) -> Option<usize> {
    if bytes.get(pos) != Some(&b'`') {
        return None;
    }
    let ticks = bytes[pos..].iter().take_while(|&&b| b == b'`').count();
    let mut j = pos + ticks;
    while j < bytes.len() {
        if bytes[j] == b'`' {
            let run = bytes[j..].iter().take_while(|&&b| b == b'`').count();
            j += run;
            if run == ticks {
                return Some(j);
            }
        } else {
            j += 1;
        }
    }
    None
}

/// Skip a Markdown link destination `](...)` starting at `bytes[pos] == b']'`.
pub(crate) fn skip_markdown_link_dest(bytes: &[u8], pos: usize) -> Option<usize> {
    if bytes.get(pos) != Some(&b']') || bytes.get(pos + 1) != Some(&b'(') {
        return None;
    }
    let mut depth = 1_usize;
    let mut j = pos + 2;
    while j < bytes.len() && depth > 0 {
        match bytes[j] {
            b'\\' if bytes.get(j + 1).is_some_and(u8::is_ascii_punctuation) => {
                j += 2;
                continue;
            }
            b'(' => depth += 1,
            b')' => depth -= 1,
            b'\n' | b'\r' => return None,
            _ => {}
        }
        j += 1;
    }
    (depth == 0).then_some(j)
}

/// Fix `CommonMark` §6.2 right-flanking bold delimiter issues introduced when MT strips spaces
/// after punctuation inside `**...**` (e.g. `**示例：**使用` -> `**示例：** 使用`), and
/// normalize CJK punctuation spacing / unclosed `（` left by MT around protected code/link spans.
pub(crate) fn fix_cjk_markdown_emphasis(text: &str) -> Cow<'_, str> {
    let emphasized = fix_cjk_bold_delimiters(text);
    match normalize_cjk_translation_punctuation(&emphasized) {
        Cow::Borrowed(_) => emphasized,
        Cow::Owned(fixed) => Cow::Owned(fixed),
    }
}

#[derive(Clone, Copy)]
enum BoldPad {
    None,
    Before,
    After,
}

fn push_bold_edit(
    out: &mut Option<String>,
    text: &str,
    copied_up_to: &mut usize,
    slice_end: usize,
    pad: BoldPad,
    next_copied: usize,
) {
    let buf = out.get_or_insert_with(|| {
        let mut s = String::with_capacity(text.len() + 8);
        s.push_str(&text[..*copied_up_to]);
        s
    });
    buf.push_str(&text[*copied_up_to..slice_end]);
    if matches!(pad, BoldPad::Before) {
        buf.push(' ');
    }
    buf.push_str("**");
    if matches!(pad, BoldPad::After) {
        buf.push(' ');
    }
    *copied_up_to = next_copied;
}

pub(crate) fn skip_backtick_run_or_span(bytes: &[u8], pos: usize) -> usize {
    skip_inline_code_span(bytes, pos)
        .unwrap_or_else(|| pos + bytes[pos..].iter().take_while(|&&b| b == b'`').count())
}

fn process_bold_marker(
    text: &str,
    i: usize,
    after: &str,
    in_bold: &mut bool,
    out: &mut Option<String>,
    copied_up_to: &mut usize,
) -> usize {
    if *in_bold {
        *in_bold = false;
        let end_ws_start = text[..i].trim_end_matches(' ').len();
        let had_trailing_space = end_ws_start < i;
        let need_space_after = matches!(
            (text[..end_ws_start].chars().next_back(), after.chars().next()),
            (Some(prev), Some(next))
                if is_cjk_or_ascii_punct(prev)
                    && !next.is_whitespace()
                    && !is_cjk_or_ascii_punct(next)
        );
        if had_trailing_space || need_space_after {
            let pad = if need_space_after {
                BoldPad::After
            } else {
                BoldPad::None
            };
            push_bold_edit(out, text, copied_up_to, end_ws_start, pad, i + 2);
        }
        return i + 2;
    }

    let prev_ws = text[..i]
        .chars()
        .next_back()
        .is_some_and(char::is_whitespace);
    let next_ws = after.chars().next().is_some_and(char::is_whitespace);
    let can_open = if prev_ws && next_ws {
        isolated_double_star_opens_bold(after)
    } else {
        has_nonempty_closing_double_star(after)
    };
    if !can_open {
        // Unmatched `**`, empty `**  **`, or operator like `2 ** 8`: leave untouched.
        return i + 2;
    }
    let ws_len = after.len() - after.trim_start_matches(' ').len();
    let need_space_before = matches!(
        (text[..i].chars().next_back(), after[ws_len..].chars().next()),
        (Some(prev), Some(next))
            if !prev.is_whitespace()
                && !is_cjk_or_ascii_punct(prev)
                && is_cjk_or_ascii_punct(next)
    );
    *in_bold = true;
    if need_space_before || ws_len > 0 {
        let pad = if need_space_before {
            BoldPad::Before
        } else {
            BoldPad::None
        };
        push_bold_edit(out, text, copied_up_to, i, pad, i + 2 + ws_len);
        i + 2 + ws_len
    } else {
        i + 2
    }
}

fn fix_cjk_bold_delimiters(text: &str) -> Cow<'_, str> {
    if !text.contains("**") {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut copied_up_to = 0_usize;
    let mut i = 0_usize;
    let mut in_bold = false;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            i = skip_backtick_run_or_span(bytes, i);
            continue;
        }
        if let Some(end) = skip_markdown_link_dest(bytes, i) {
            i = end;
            continue;
        }
        let rest = &text[i..];
        if rest.starts_with("***") {
            i += bytes[i..].iter().take_while(|&&b| b == b'*').count();
            continue;
        }
        if let Some(after) = rest.strip_prefix("**") {
            i = process_bold_marker(text, i, after, &mut in_bold, &mut out, &mut copied_up_to);
            continue;
        }
        i += rest.chars().next().map_or(1, char::len_utf8);
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied_up_to..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(text),
    }
}

fn is_blank_line_break(bytes: &[u8], i: usize) -> bool {
    let mut j = match bytes.get(i) {
        Some(b'\r') if bytes.get(i + 1) == Some(&b'\n') => i + 2,
        Some(b'\n' | b'\r') => i + 1,
        _ => return false,
    };
    while matches!(bytes.get(j), Some(b' ' | b'\t')) {
        j += 1;
    }
    matches!(bytes.get(j), Some(b'\n' | b'\r'))
}

fn scan_double_stars_before_blank(after: &str) -> (usize, bool, bool) {
    let bytes = after.as_bytes();
    let mut i = 0_usize;
    let mut saw_non_ws = false;
    let mut count = 0_usize;
    let mut first_valid_closing = false;
    let mut first_closing_preceded_by_ws = false;

    while i < bytes.len() {
        if is_blank_line_break(bytes, i) {
            break;
        }
        let rest = &after[i..];
        if bytes[i] == b'`' {
            i = skip_backtick_run_or_span(bytes, i);
            saw_non_ws = true;
            continue;
        }
        if let Some(end) = skip_markdown_link_dest(bytes, i) {
            i = end;
            saw_non_ws = true;
            continue;
        }
        if rest.starts_with("***") {
            i += bytes[i..].iter().take_while(|&&b| b == b'*').count();
            saw_non_ws = true;
            continue;
        }
        if rest.starts_with("**") {
            if count == 0 {
                first_valid_closing = saw_non_ws;
                first_closing_preceded_by_ws = after[..i]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace);
            }
            count += 1;
            i += 2;
            continue;
        }
        let ch = rest.chars().next().unwrap_or(' ');
        if !ch.is_whitespace() {
            saw_non_ws = true;
        }
        i += ch.len_utf8();
    }
    (count, first_valid_closing, first_closing_preceded_by_ws)
}

/// Check whether `after` contains a matching closing `**` with at least one non-whitespace
/// character inside, outside inline code spans, `***+` runs, and before a blank-line break.
fn has_nonempty_closing_double_star(after: &str) -> bool {
    let (count, first_valid, _) = scan_double_stars_before_blank(after);
    count > 0 && first_valid
}

/// For a `**` surrounded by whitespace on both sides, only treat it as opening bold when the
/// remaining non-code `**` count before the next blank line is odd and its matching `**` is
/// preceded by whitespace (protecting expressions like `计算 2 ** 8，**注意：**不能溢出`).
fn isolated_double_star_opens_bold(after: &str) -> bool {
    let (count, first_valid, closing_preceded_by_ws) = scan_double_stars_before_blank(after);
    first_valid && count % 2 == 1 && closing_preceded_by_ws
}

const fn is_cjk_or_ascii_punct(ch: char) -> bool {
    ch.is_ascii_punctuation()
        || matches!(
            ch,
            '：' | '。'
                | '，'
                | '、'
                | '；'
                | '！'
                | '？'
                | '）'
                | '（'
                | '”'
                | '“'
                | '’'
                | '‘'
                | '》'
                | '《'
                | '】'
                | '【'
                | '」'
                | '「'
                | '』'
                | '『'
                | '—'
                | '…'
                | '·'
                | '～'
                | '［'
                | '］'
                | '〈'
                | '〉'
                | '〔'
                | '〕'
        )
}

const fn is_cjk_no_space_before(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。'
            | '：'
            | '；'
            | '、'
            | '！'
            | '？'
            | '）'
            | '】'
            | '》'
            | '”'
            | '’'
            | '」'
            | '』'
    )
}

const fn is_cjk_no_space_after(ch: char) -> bool {
    matches!(
        ch,
        '（' | '【' | '《' | '、' | '：' | '，' | '；' | '“' | '‘' | '「' | '『'
    )
}

/// Fast O(N) zero-allocation check for whether `text` has any ASCII space directly adjacent
/// to CJK fullwidth punctuation.
fn has_adjacent_cjk_punct_space(text: &str) -> bool {
    let mut prev = '\0';
    for ch in text.chars() {
        if (prev == ' ' && is_cjk_no_space_before(ch)) || (ch == ' ' && is_cjk_no_space_after(prev))
        {
            return true;
        }
        prev = ch;
    }
    false
}

fn is_nonempty_inline_ws(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b == b' ' || b == b'\t')
}

/// Check if the current output line ends with a Markdown structural prefix (ATX heading,
/// nested blockquote, list marker, or whitespace-only indent) so we never eat structural spaces
/// before CJK punctuation.
fn ends_with_markdown_line_prefix(out: &str) -> bool {
    let line = out.rsplit(['\n', '\r']).next().unwrap_or(out);
    let mut rest = line.trim_start_matches([' ', '\t']);
    if rest.is_empty() {
        return true;
    }
    while let Some(after) = rest.strip_prefix('>') {
        rest = after.trim_start_matches([' ', '\t']);
        if rest.is_empty() {
            return true;
        }
    }
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) && is_nonempty_inline_ws(&rest[hashes..]) {
        return true;
    }
    if rest
        .strip_prefix(['-', '*', '+'])
        .is_some_and(is_nonempty_inline_ws)
    {
        return true;
    }
    ordered_list_prefix_len(rest)
        .is_some_and(|n| rest[n..].bytes().all(|b| b == b' ' || b == b'\t'))
}

/// Strip spurious ASCII spaces injected by MT around `<span class="notranslate">` next to CJK
/// fullwidth punctuation (e.g. ``[`Arc`](url) ：`` -> ``[`Arc`](url)：``) and close unclosed `（`
/// dropped by MT right after a protected code/link span (e.g.
/// ``（如[`AtomicBool::new`](url)进行初始化。`` -> ``（如[`AtomicBool::new`](url)）进行初始化。``).
pub(crate) fn normalize_cjk_translation_punctuation(text: &str) -> Cow<'_, str> {
    let needs_space_pass = has_adjacent_cjk_punct_space(text);
    if !needs_space_pass {
        return repair_unclosed_cjk_open_paren(text).map_or(Cow::Borrowed(text), Cow::Owned);
    }

    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0_usize;
    let mut changed = false;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            let end = skip_backtick_run_or_span(bytes, i);
            out.push_str(&text[i..end]);
            i = end;
            continue;
        }
        if let Some(end) = skip_markdown_link_dest(bytes, i) {
            out.push_str(&text[i..end]);
            i = end;
            continue;
        }

        let ch = text[i..].chars().next().unwrap_or(' ');
        if is_cjk_no_space_before(ch) && !ends_with_markdown_line_prefix(&out) {
            while out.ends_with(' ') {
                out.pop();
                changed = true;
            }
        }
        out.push(ch);
        i += ch.len_utf8();
        if is_cjk_no_space_after(ch) {
            let mut probe = i;
            while bytes.get(probe) == Some(&b' ') {
                probe += 1;
            }
            if probe > i && !matches!(bytes.get(probe), Some(b'\n' | b'\r')) {
                i = probe;
                changed = true;
            }
        }
    }

    let base: &str = if changed { &out } else { text };
    if let Some(repaired) = repair_unclosed_cjk_open_paren(base) {
        return Cow::Owned(repaired);
    }

    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

/// Skip a Markdown inline/reference link `[...](...)`, `[foo][bar]`, or inline code span `` `...` ``.
fn skip_code_or_link_span(text: &str, pos: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(pos) == Some(&b'`') {
        return skip_inline_code_span(bytes, pos);
    }
    if bytes.get(pos) == Some(&b'[') {
        let mut j = pos + 1;
        let mut bracket_depth = 1_usize;
        while j < bytes.len() {
            if bytes[j] == b'\\' && bytes.get(j + 1).is_some_and(u8::is_ascii_punctuation) {
                j += 2;
                continue;
            }
            if bytes[j] == b'`' {
                j = skip_backtick_run_or_span(bytes, j);
                continue;
            }
            if bytes[j] == b'[' {
                bracket_depth += 1;
                j += 1;
                continue;
            }
            if bytes[j] == b']' {
                bracket_depth -= 1;
                if bracket_depth > 0 {
                    j += 1;
                    continue;
                }
                if let Some(end) = skip_markdown_link_dest(bytes, j) {
                    return Some(end);
                }
                // Full reference link `[foo][bar]`.
                if bytes.get(j + 1) == Some(&b'[') {
                    let mut k = j + 2;
                    while k < bytes.len() && !matches!(bytes[k], b']' | b'\n' | b'\r') {
                        if bytes[k] == b'\\'
                            && bytes.get(k + 1).is_some_and(u8::is_ascii_punctuation)
                        {
                            k += 2;
                            continue;
                        }
                        k += 1;
                    }
                    if bytes.get(k) == Some(&b']') {
                        return Some(k + 1);
                    }
                }
                return Some(j + 1);
            }
            if matches!(bytes[j], b'\n' | b'\r') {
                return None;
            }
            j += 1;
        }
    }
    None
}

/// Repair an unclosed CJK `（` introduced when MT drops the matching `）` right after a
/// `<span class="notranslate">` code/link token (e.g. ``（如[`AtomicBool::new`](url)进行初始化。``).
fn repair_unclosed_cjk_open_paren(text: &str) -> Option<String> {
    if !text.contains('（') {
        return None;
    }
    let bytes = text.as_bytes();
    let mut stack: Vec<usize> = Vec::new();
    let mut ascii_open = 0_usize;
    let mut ascii_close = 0_usize;
    let mut i = 0_usize;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            i = skip_backtick_run_or_span(bytes, i);
            continue;
        }
        if let Some(end) = skip_markdown_link_dest(bytes, i) {
            i = end;
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        if ch == '（' {
            stack.push(i);
        } else if ch == '）' {
            stack.pop();
        } else if ch == '(' {
            ascii_open += 1;
        } else if ch == ')' {
            ascii_close += 1;
        }
        i += ch.len_utf8();
    }

    if stack.len() != 1 {
        return None;
    }
    let open_pos = stack[0];
    let after_open = open_pos + '（'.len_utf8();
    let rest = &text[after_open..];

    let intro_len = ["例如", "比如", "诸如", "如"]
        .iter()
        .find_map(|prefix| rest.starts_with(prefix).then_some(prefix.len()))?;
    let mut cursor = after_open + intro_len;
    loop {
        let tail = &text[cursor..];
        if let Some(p) = ["，", "：", ",", ":"].iter().find(|p| tail.starts_with(*p)) {
            cursor += p.len();
        } else if let Some(b' ') = bytes.get(cursor) {
            cursor += 1;
        } else {
            break;
        }
    }
    let mut end_of_items = skip_code_or_link_span(text, cursor)?;
    loop {
        let mut sep_start = end_of_items;
        while bytes.get(sep_start) == Some(&b' ') {
            sep_start += 1;
        }
        let tail = &text[sep_start..];
        let sep_len = ["、", "，", "以及", "及", "或", "和", ","]
            .iter()
            .find_map(|sep| tail.starts_with(sep).then_some(sep.len()));
        let Some(sep) = sep_len else {
            break;
        };
        let mut next = sep_start + sep;
        while bytes.get(next) == Some(&b' ') {
            next += 1;
        }
        if let Some(next_end) = skip_code_or_link_span(text, next) {
            end_of_items = next_end;
        } else {
            break;
        }
    }

    let mut probe = end_of_items;
    while bytes.get(probe) == Some(&b' ') {
        probe += 1;
    }
    let after_close = if bytes.get(probe) == Some(&b')') && ascii_close > ascii_open {
        probe + 1
    } else if text[probe..].chars().next().is_some_and(|c| !c.is_ascii()) {
        probe
    } else {
        end_of_items
    };
    let mut repaired = String::with_capacity(text.len() + '）'.len_utf8());
    repaired.push_str(&text[..end_of_items]);
    repaired.push('）');
    repaired.push_str(&text[after_close..]);
    Some(repaired)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_cjk_by_display_width() {
        let s = truncate_single_line("第一行注释\n第二行非常长非常长的中文描述", 12);
        assert!(s.ends_with('…'), "long line must end with ellipsis: {s}");
        assert!(s.starts_with("第一行"), "prefix should be kept: {s}");
    }

    #[test]
    fn does_not_truncate_exact_fit_strings() {
        assert_eq!(
            truncate_single_line("1234567890", 10),
            "1234567890",
            "exact-fit ASCII string must not be truncated"
        );
        assert_eq!(
            truncate_single_line("一二三四五", 10),
            "一二三四五",
            "exact-fit CJK string (10 cols) must not be truncated"
        );
    }

    #[test]
    fn truncate_normalizes_tabs_and_preserves_zwj_and_combining_marks() {
        assert_eq!(
            truncate_single_line("a\tb\tc", 20),
            "a b c",
            "tabs must normalize to spaces"
        );
        // Combining acute accent after 'e' must not be split off.
        let combining = "1234567e\u{0301}tail";
        let truncated = truncate_single_line(combining, 9);
        assert!(
            !truncated.ends_with("e…"),
            "must not split combining mark from base char: {truncated:?}"
        );
        // ZWJ family/astronaut emoji must not be cut mid-sequence.
        let zwj = "1234567\u{1F469}\u{200D}\u{1F680}end";
        let trunc_zwj = truncate_single_line(zwj, 9);
        assert!(
            !trunc_zwj.contains("\u{1F469}…") && !trunc_zwj.contains("\u{200D}…"),
            "must not split ZWJ sequence: {trunc_zwj:?}"
        );
    }

    #[test]
    fn keeps_short_multiline_text_without_ellipsis() {
        let s = truncate_single_line("  line one  \n\n  line two  ", 40);
        assert_eq!(s, "line one line two", "short multiline must join cleanly");
    }

    #[test]
    fn handles_empty_and_whitespace_only_text() {
        assert_eq!(
            truncate_single_line("  \n\t\n  ", 20),
            "",
            "whitespace-only input should return empty string"
        );
    }

    #[test]
    fn formats_hover_modes() {
        assert_eq!(
            format_hover_markdown("orig", Cow::Borrowed("译文"), HoverDisplayMode::Replace),
            "译文"
        );
        assert_eq!(
            format_hover_markdown("orig", Cow::Borrowed("译文"), HoverDisplayMode::AppendBelow),
            "orig\n\n---\n\n译文"
        );
        assert_eq!(
            format_hover_markdown(
                "orig",
                Cow::Borrowed("译文"),
                HoverDisplayMode::PrependAbove
            ),
            "译文\n\n---\n\norig"
        );
    }

    #[test]
    fn unwraps_soft_comment_newlines_while_preserving_paragraphs_lists_headings_and_fences() {
        let input = "# Title\nParagraph after heading.\n\nFirst line of\nwrapped sentence.\n\n- item one\n- item two\n\n```rust\nlet x = 1;\nlet y = 2;\n```\nParagraph after fence.";
        let unwrapped = unwrap_comment_soft_newlines(input);
        assert_eq!(
            unwrapped,
            "# Title\nParagraph after heading.\n\nFirst line of wrapped sentence.\n\n- item one\n- item two\n\n```rust\nlet x = 1;\nlet y = 2;\n```\nParagraph after fence.",
            "headings and fences must stay separated from following paragraphs"
        );
        assert!(
            matches!(
                unwrap_comment_soft_newlines("Single line"),
                Cow::Borrowed("Single line")
            ),
            "single-line input must borrow without allocation"
        );
        assert!(
            opening_fence("    ```rust").is_none(),
            "4-space indented fence is not an opening fence"
        );
        assert!(
            !is_closing_fence("    ```", '`', 3),
            "4-space indented line is not a closing fence"
        );
        assert_eq!(
            split_heading_prefix("## Heading"),
            Some(("##", "Heading")),
            "ATX heading should split cleanly"
        );
        assert_eq!(
            split_heading_prefix("#not-a-heading"),
            None,
            "missing space after # is not an ATX heading"
        );
        assert_eq!(
            unwrap_comment_soft_newlines(
                "hello world!\ni come back.\ni come back.\ne.g.\nexample stays joined."
            ),
            "hello world!\ni come back.\ni come back.\ne.g. example stays joined.",
            "sentence-ending lines must preserve hard newlines while abbreviations keep soft-unwrapping"
        );
    }

    #[test]
    fn emphasis_fixer_preserves_unmatched_power_operator_and_borrows_when_clean() {
        assert!(
            matches!(
                fix_cjk_markdown_emphasis("2 ** 8 = 256"),
                Cow::Borrowed("2 ** 8 = 256")
            ),
            "unmatched ** must borrow without allocating"
        );
        assert!(
            matches!(
                fix_cjk_markdown_emphasis("**粗体** 文本"),
                Cow::Borrowed("**粗体** 文本")
            ),
            "already clean bold must borrow without allocating"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("2 ** 8 and `**ptr`"),
            "2 ** 8 and `**ptr`"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("a **  ** b"),
            "a **  ** b",
            "whitespace-only **  ** must be left untouched"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("2 ** 8\n\n**正常粗体**"),
            "2 ** 8\n\n**正常粗体**"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("Use ``**a：**b`` and **示例：**使用"),
            "Use ``**a：**b`` and **示例：** 使用"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("使用**（重要）**功能"),
            "使用 **（重要）** 功能"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("计算 2 ** 8，**注意：**不能溢出"),
            "计算 2 ** 8，**注意：** 不能溢出",
            "power operator ** must not pair with a later bold opener"
        );
    }

    #[test]
    fn normalizes_cjk_punctuation_spacing_and_closes_dropped_example_paren() {
        assert_eq!(
            normalize_cjk_translation_punctuation(
                "原子类型可以存储在静态变量中，使用常量初始化器（如[`AtomicBool::new`](https://doc.rust-lang.org/stable/core/sync/atomic/struct.AtomicBool.html#method.new)进行初始化。"
            ),
            "原子类型可以存储在静态变量中，使用常量初始化器（如[`AtomicBool::new`](https://doc.rust-lang.org/stable/core/sync/atomic/struct.AtomicBool.html#method.new)）进行初始化。"
        );
        assert_eq!(
            normalize_cjk_translation_punctuation(
                "- [`Arc`](file:///sync.rs) ：原子引用计数指针，包括 `AtomicBool` 、 `AtomicIsize` 等（ `thumbv6m-*` ） 。"
            ),
            "- [`Arc`](file:///sync.rs)：原子引用计数指针，包括 `AtomicBool`、`AtomicIsize` 等（`thumbv6m-*`）。"
        );
        assert_eq!(
            normalize_cjk_translation_punctuation("- ”保留”\n## ”标题”\n> - ”条目”"),
            "- ”保留”\n## ”标题”\n> - ”条目”",
            "Markdown structural prefix spaces before CJK closing quotes must be preserved"
        );
        assert_eq!(
            normalize_cjk_translation_punctuation("注意：  \n下一行"),
            "注意：  \n下一行",
            "trailing Markdown hard break spaces after CJK colon must be preserved"
        );
        assert_eq!(
            normalize_cjk_translation_punctuation("保留 `a ： b` 和 [链接](https://example.com/a)"),
            "保留 `a ： b` 和 [链接](https://example.com/a)"
        );
    }

    #[test]
    fn zero_max_cols_disables_truncation_and_wrap_to_lines_respects_budget() {
        let long = "第一段较长的中文说明用于测试不截断模式\n第二段内容紧随其后";
        let full = truncate_single_line(long, 0);
        assert!(!full.ends_with('…'), "max_cols=0 must not truncate");
        assert!(full.contains("第一段") && full.contains("第二段"));

        let wrapped = wrap_to_lines_full("第一段中文说明\n\n第二段中文说明", 20, 4);
        assert_eq!(wrapped, vec!["第一段中文说明", "第二段中文说明"]);

        let folded = wrap_to_lines_full("一二三四五六七八九十\n\n第二段\n\n第三段", 16, 2);
        assert_eq!(folded.len(), 2, "must cap at max_lines=2");
        assert_eq!(folded[0], "一二三四五六七八");
        assert_eq!(folded[1], "九十 第二段 第三段");
    }

    #[test]
    fn normalize_cjk_punctuation_borrows_without_allocation_when_already_clean() {
        let clean = "线程安全的引用计数指针，包括 `AtomicBool`、`AtomicIsize` 等（详见 [`Arc`](file:///sync.rs)）。";
        assert!(
            matches!(
                normalize_cjk_translation_punctuation(clean),
                Cow::Borrowed(_)
            ),
            "clean text must borrow without allocation"
        );
    }

    #[test]
    fn repair_unclosed_cjk_paren_handles_comma_intro_and_reference_links() {
        let multi = "支持多种原子类型（如 `AtomicBool`、`AtomicUsize` 和 [`AtomicPtr`](https://doc.rust-lang.org/stable/core/sync/atomic/struct.AtomicPtr.html)用于无锁编程。";
        assert_eq!(
            normalize_cjk_translation_punctuation(multi),
            "支持多种原子类型（如 `AtomicBool`、`AtomicUsize` 和 [`AtomicPtr`](https://doc.rust-lang.org/stable/core/sync/atomic/struct.AtomicPtr.html)）用于无锁编程。"
        );

        let comma_intro = "支持异步原语（例如，[`Mutex`][m]，`RwLock` 以及 `Notify`用于并发。";
        assert_eq!(
            normalize_cjk_translation_punctuation(comma_intro),
            "支持异步原语（例如，[`Mutex`][m]，`RwLock` 以及 `Notify`）用于并发。",
            "must support （例如，, full reference link [foo][bar], ，, and 以及"
        );

        let balanced = "原子类型（如 `AtomicBool`）可用于静态变量。";
        assert_eq!(normalize_cjk_translation_punctuation(balanced), balanced);
    }

    #[test]
    fn wrap_to_lines_boundary_cases_single_line_and_zero_width() {
        let single = truncate_single_line("第一段很长的中文内容\n\n第二段内容", 12);
        assert!(single.ends_with('…'));

        assert_eq!(wrap_to_lines_full("hello", 0, 3), vec!["hello"]);
        assert_eq!(wrap_to_lines_full("hello", 10, 0), Vec::<String>::new());
    }

    #[test]
    fn truncate_single_line_fills_exact_budget_before_ellipsis() {
        assert_eq!(
            truncate_single_line("1234567890", 8),
            "1234567…",
            "ASCII truncation must use all 7 columns before ellipsis"
        );
        assert_eq!(
            truncate_single_line("一二三四五", 8),
            "一二三…",
            "CJK truncation must keep 3 wide chars (6 cols) before ellipsis (7 cols <= 8)"
        );
        let mixed = format!("{}文不", "a".repeat(77));
        let expected = format!("{}文…", "a".repeat(77));
        assert_eq!(
            truncate_single_line(&mixed, 80),
            expected,
            "mixed line at max_cols=80 must include '文' (col 79) before ellipsis (col 80)"
        );
    }

    #[test]
    fn wrap_to_lines_full_wraps_without_truncating_final_line() {
        let wrapped = wrap_to_lines_full(
            "一二三四五六七八九十\n\n第二段非常非常非常长的中文内容",
            16,
            2,
        );
        assert_eq!(wrapped.len(), 2, "must cap line count at max_lines=2");
        assert_eq!(wrapped[0], "一二三四五六七八");
        assert!(
            !wrapped[1].ends_with('…'),
            "KeepFull must not append ellipsis: {:?}",
            wrapped[1]
        );
        assert_eq!(wrapped[1], "九十 第二段非常非常非常长的中文内容");
        assert_eq!(
            wrap_to_lines_full("第一段非常长的内容\n第二段非常长的内容", 12, 1),
            vec!["第一段非常长的内容 第二段非常长的内容"],
            "single-line KeepFull must return complete collapsed line"
        );
    }

    #[test]
    fn wrap_to_lines_full_never_exceeds_max_lines_when_final_line_is_long() {
        let text = format!(
            "Line one.\nLine two.\n{}",
            "这是一段超过八十列显示宽度的最后一行翻译文本".repeat(3)
        );
        let wrapped = wrap_to_lines_full(&text, 80, 3);
        assert_eq!(wrapped.len(), 3, "must never exceed max_lines=3");
        assert_eq!(wrapped[0], "Line one.");
        assert_eq!(wrapped[1], "Line two.");
        assert!(wrapped[2].starts_with("这是一段超过八十列"));
    }

    #[test]
    fn split_doxygen_tag_prefix_handles_escaped_directions_case_and_non_tags() {
        assert_eq!(
            split_doxygen_tag_prefix("@param[in,out] buf Output buffer."),
            Some(("@param[in,out] buf ", "Output buffer."))
        );
        assert_eq!(
            split_doxygen_tag_prefix("@param {string} name User name."),
            Some(("@param {string} name ", "User name."))
        );
        assert_eq!(
            split_doxygen_tag_prefix("@returns {Promise<number>} Count."),
            Some(("@returns {Promise<number>} ", "Count."))
        );
        assert_eq!(
            split_doxygen_tag_prefix("@note[not_a_dir] text"),
            None,
            "direction qualifier [...] must be restricted to @param"
        );
        assert_eq!(
            split_doxygen_tag_prefix(r"\@param \_\_t Arbitrary value."),
            Some((r"\@param \_\_t ", "Arbitrary value."))
        );
        assert_eq!(
            split_doxygen_tag_prefix(r"\\throws std::runtime_error On I/O failure."),
            Some((r"\\throws std::runtime_error ", "On I/O failure."))
        );
        assert_eq!(
            split_doxygen_tag_prefix("@PARAM count Total items."),
            Some(("@PARAM count ", "Total items."))
        );
        assert_eq!(split_doxygen_tag_prefix("@return"), Some(("@return", "")));
        assert_eq!(split_doxygen_tag_prefix("user@example.com"), None);
        assert_eq!(split_doxygen_tag_prefix("@a short"), None);
    }

    #[test]
    fn unwrap_comment_soft_newlines_keeps_periodless_doxygen_and_unwraps_continuations() {
        let input = "@brief Constructs a sketch\n@param width The width of the matrix\nmeasured in buckets.\n@param depth Number of hash functions";
        assert_eq!(
            unwrap_comment_soft_newlines(input),
            "@brief Constructs a sketch\n@param width The width of the matrix measured in buckets.\n@param depth Number of hash functions"
        );
    }

    #[test]
    fn wrap_to_lines_boundary_limits_zero_and_one() {
        assert_eq!(wrap_to_lines_full("hello", 80, 0), Vec::<String>::new());
        assert_eq!(wrap_to_lines_full("a\nb\nc", 80, 1), vec!["a b c"]);
        assert_eq!(wrap_to_lines_full("   \n  ", 80, 1), Vec::<String>::new());
    }

    #[test]
    fn build_and_collect_bare_doxygen_tags_never_panics_on_empty_body() {
        let normalized = String::from("@deprecated\n@param width Width of the sketch\n@brief");
        let mut texts = Vec::new();
        let specs = build_line_specs(&normalized, LineSplitMode::PerLine, &mut texts);
        assert_eq!(texts, vec!["Width of the sketch"]);
        assert_eq!(specs.len(), 3);

        let items = vec![Some(BatchTranslateItem {
            text: "草图的宽度".to_owned(),
            provider_id: "mock".to_owned(),
            from_cache: false,
            skipped: false,
        })];
        let mut iter = items.into_iter();
        let merged = collect_block_translation(&normalized, &specs, &mut iter)
            .expect("bare tags with translated sibling should reassemble");
        assert_eq!(merged, "@deprecated\n@param width 草图的宽度\n@brief");
    }

    #[test]
    fn format_markdown_hard_breaks_preserves_fences_and_blank_paragraphs() {
        assert!(matches!(
            format_markdown_hard_breaks("single line"),
            Cow::Borrowed("single line")
        ));
        let input = "@brief 构造草图\n@param width 宽度\n\n```cpp\nint a = 1;\nint b = 2;\n```";
        assert_eq!(
            format_markdown_hard_breaks(input).as_ref(),
            "@brief 构造草图  \n@param width 宽度\n\n```cpp\nint a = 1;\nint b = 2;\n```"
        );
        assert_eq!(
            format_markdown_hard_breaks("line one\\\nline two").as_ref(),
            "line one\\\nline two",
            "CommonMark backslash hard break must not get double trailing spaces"
        );
    }

    #[test]
    fn unwrap_comment_soft_newlines_preserves_blank_lines_inside_fences() {
        let input = "Intro paragraph\nwraps here.\n```rust\nfn main() {\n\n    let x = 1;\n}\n```\nAfter fence\nwraps cleanly.";
        assert_eq!(
            unwrap_comment_soft_newlines(input),
            "Intro paragraph wraps here.\n```rust\nfn main() {\n\n    let x = 1;\n}\n```\nAfter fence wraps cleanly."
        );
        assert_eq!(
            unwrap_comment_soft_newlines("> quote line\n>\n> second quote line"),
            "> quote line\n>\n> second quote line",
            "bare blockquote marker must separate paragraphs"
        );
    }

    #[test]
    fn build_and_collect_fenced_code_stays_verbatim_in_per_line_and_doxygen_modes() {
        let normalized = String::from(
            "Intro line\n```python\n@decorator\ndef foo():\n\n    return 1\n```\nOutro line",
        );
        let mut texts = Vec::new();
        let specs = build_line_specs(&normalized, LineSplitMode::PerLine, &mut texts);
        assert_eq!(
            texts,
            vec!["Intro line", "Outro line"],
            "fenced code lines must not be queued for translation"
        );
        let items = vec![
            Some(BatchTranslateItem {
                text: "介绍行".to_owned(),
                provider_id: "mock".to_owned(),
                from_cache: false,
                skipped: false,
            }),
            Some(BatchTranslateItem {
                text: "结尾行".to_owned(),
                provider_id: "mock".to_owned(),
                from_cache: false,
                skipped: false,
            }),
        ];
        let merged =
            collect_block_translation(&normalized, &specs, &mut items.into_iter()).expect("merged");
        assert_eq!(
            merged,
            "介绍行\n```python\n@decorator\ndef foo():\n\n    return 1\n```\n结尾行"
        );

        let doxygen =
            String::from("@brief Summary\n```py\n@staticmethod\ndef bar():\n    pass\n```");
        let mut d_texts = Vec::new();
        let d_specs = build_line_specs(&doxygen, LineSplitMode::DoxygenOnly, &mut d_texts);
        assert_eq!(
            d_texts,
            vec!["Summary"],
            "DoxygenOnly mode must keep fenced @decorator code verbatim"
        );
        let d_items = vec![Some(BatchTranslateItem {
            text: "摘要".to_owned(),
            provider_id: "mock".to_owned(),
            from_cache: false,
            skipped: false,
        })];
        let d_merged = collect_block_translation(&doxygen, &d_specs, &mut d_items.into_iter())
            .expect("doxygen merged");
        assert_eq!(
            d_merged,
            "@brief 摘要\n```py\n@staticmethod\ndef bar():\n    pass\n```"
        );

        let fence_only = String::from("```rust\nlet x = 1;\n```");
        let mut f_texts = Vec::new();
        let f_specs = build_line_specs(&fence_only, LineSplitMode::PerLine, &mut f_texts);
        assert_eq!(f_texts, Vec::<String>::new());
        assert_eq!(
            collect_block_translation(&fence_only, &f_specs, &mut std::iter::empty()),
            None,
            "fence-only block with no prose must return None"
        );
    }

    #[test]
    fn wrap_to_lines_keeps_zwj_emoji_intact_on_non_overflow_line() {
        let input = format!("{}👩‍🚀 end", "a".repeat(10));
        let wrapped = wrap_to_lines_full(&input, 12, 3);
        assert_eq!(
            wrapped,
            vec![format!("{}👩‍🚀", "a".repeat(10)), "end".to_owned()],
            "ZWJ emoji at wrap_width on a non-overflow line must not split after U+200D"
        );
    }

    #[test]
    fn build_line_specs_protects_fences_in_doxygen_only_and_preserves_paragraph_breaks() {
        let fenced_only_prose = "Intro line\n```rust\nlet x = 1;\n```\nOutro line";
        let mut d_texts = Vec::new();
        let d_specs = build_line_specs(fenced_only_prose, LineSplitMode::DoxygenOnly, &mut d_texts);
        assert_eq!(
            d_texts,
            vec!["Intro line", "Outro line"],
            "DoxygenOnly mode must keep fenced code blocks out of translation payload"
        );
        assert!(
            d_specs.iter().any(|s| matches!(s, LineSpec::Verbatim(_))),
            "fenced lines must be marked Verbatim"
        );

        let multi_para = "\n\nFirst paragraph.\n\n\nSecond paragraph.\n\n";
        let mut p_texts = Vec::new();
        let p_specs = build_line_specs(multi_para, LineSplitMode::PerLine, &mut p_texts);
        assert_eq!(p_texts, vec!["First paragraph.", "Second paragraph."]);
        let p_items = vec![
            Some(BatchTranslateItem {
                text: "第一段。".to_owned(),
                provider_id: "mock".to_owned(),
                from_cache: false,
                skipped: false,
            }),
            Some(BatchTranslateItem {
                text: "第二段。".to_owned(),
                provider_id: "mock".to_owned(),
                from_cache: false,
                skipped: false,
            }),
        ];
        let merged = collect_block_translation(multi_para, &p_specs, &mut p_items.into_iter())
            .expect("merged paragraphs");
        assert_eq!(merged, "第一段。\n\n第二段。");
        assert_eq!(format_markdown_hard_breaks(&merged), "第一段。\n\n第二段。");
    }

    #[test]
    fn collect_block_translation_consumes_all_slots_on_partial_missing_items() {
        let block = "First line\nSecond line";
        let mut texts = Vec::new();
        let specs = build_line_specs(block, LineSplitMode::PerLine, &mut texts);
        let mut iter = vec![
            None,
            Some(BatchTranslateItem {
                text: "第二行".to_owned(),
                provider_id: "mock".to_owned(),
                from_cache: false,
                skipped: false,
            }),
            Some(BatchTranslateItem {
                text: "下一块".to_owned(),
                provider_id: "mock".to_owned(),
                from_cache: false,
                skipped: false,
            }),
        ]
        .into_iter();
        assert_eq!(collect_block_translation(block, &specs, &mut iter), None);
        assert_eq!(
            iter.next().flatten().map(|i| i.text),
            Some("下一块".to_owned()),
            "must advance past both slots of the failed block"
        );
    }

    #[test]
    fn repair_unclosed_cjk_open_paren_avoids_doubling_mixed_ascii_close() {
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 `AtomicBool`)。").as_deref(),
            Some("（如 `AtomicBool`）。")
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 `AtomicBool` ) 进行初始化").as_deref(),
            Some("（如 `AtomicBool`） 进行初始化")
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("(说明（如 `foo`)").as_deref(),
            Some("(说明（如 `foo`）)")
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 `AtomicBool` 进行初始化").as_deref(),
            Some("（如 `AtomicBool`）进行初始化"),
            "space before CJK continuation is trimmed when closing dropped paren"
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 `AtomicBool` is used").as_deref(),
            Some("（如 `AtomicBool`） is used"),
            "trailing space before ASCII continuation is preserved when no ')' is consumed"
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 [[u8; 4]](https://example.com)进行初始化")
                .as_deref(),
            Some("（如 [[u8; 4]](https://example.com)）进行初始化"),
            "nested brackets inside link label must stay intact"
        );
    }

    #[test]
    fn wave4_hard_break_indented_fence_and_post_norm_noop_regressions() {
        assert_eq!(
            unwrap_comment_soft_newlines("Notify the devs.\nNext line."),
            "Notify the devs.\nNext line.",
            "word ending in vs. must preserve hard line break"
        );

        let indented = "  ```rust\n  let x = 1;\n  ```";
        assert_eq!(
            unwrap_comment_soft_newlines(indented),
            indented,
            "line-0 indented opening fence must keep leading spaces"
        );

        let specs = [LineSpec::Translatable {
            prefix: 0..0,
            body: 0.."**示例：** 使用".len(),
            has_batch_item: true,
        }];
        let mut iter = std::iter::once(Some(BatchTranslateItem {
            text: "**示例：**使用".to_owned(),
            provider_id: "mock".to_owned(),
            from_cache: false,
            skipped: false,
        }));
        assert_eq!(
            collect_block_translation("**示例：** 使用", &specs, &mut iter),
            None,
            "translation that normalizes back to original must not emit duplicate"
        );
    }

    #[test]
    fn strip_blockquote_markers_enforces_commonmark_indent_and_max_depth() {
        assert_eq!(
            strip_blockquote_markers("> hello", usize::MAX),
            ("> ", "hello", 1)
        );
        assert_eq!(
            strip_blockquote_markers("   > hello", usize::MAX),
            ("   > ", "hello", 1),
            "up to 3 leading spaces are valid blockquote indent"
        );
        assert_eq!(
            strip_blockquote_markers("    > code", usize::MAX),
            ("", "    > code", 0),
            "4 leading spaces start an indented code block, not a blockquote"
        );
        assert_eq!(
            strip_blockquote_markers("\t> code", usize::MAX),
            ("", "\t> code", 0),
            "leading tab equals 4-space indent, not a blockquote"
        );
        assert_eq!(
            strip_blockquote_markers("> > > deep", 2),
            ("> > ", "> deep", 2),
            "max_depth must cap stripped markers"
        );
        assert_eq!(
            strip_blockquote_markers(">    > nested", usize::MAX),
            (">    > ", "nested", 2),
            "optional space + 3 indent spaces before nested > is valid"
        );
        assert_eq!(
            strip_blockquote_markers(">     > code", usize::MAX),
            ("> ", "    > code", 1),
            "optional space + 4 indent spaces inside outer > is indented code"
        );
    }

    #[test]
    fn bold_fixer_stops_at_whitespace_blank_lines_and_cr_cr_breaks() {
        assert_eq!(
            fix_cjk_markdown_emphasis("foo **bar\n \n**示例：**使用"),
            "foo **bar\n \n**示例：** 使用",
            "whitespace-only blank line must separate unmatched ** from later bold"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("foo **bar\n\t  \r\n**示例：**使用"),
            "foo **bar\n\t  \r\n**示例：** 使用",
            "mixed whitespace + CRLF blank line must separate unmatched **"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("foo **bar\r\r**示例：**使用"),
            "foo **bar\r\r**示例：** 使用",
            "standalone CR-CR blank line must separate unmatched **"
        );
    }

    #[test]
    fn normalize_cjk_punctuation_preserves_multi_space_prefixes_and_tab_blockquotes() {
        let input = "##  ”标题”\n-  ”保留”\n*   ”保留”\n+  ”保留”\n1.  ”条目”\n1.\t ”条目”\n>\t ”引用”\n>\t -  ”嵌套”\n> 普通 ”文本”";
        let expected = "##  ”标题”\n-  ”保留”\n*   ”保留”\n+  ”保留”\n1.  ”条目”\n1.\t ”条目”\n>\t ”引用”\n>\t -  ”嵌套”\n> 普通”文本”";
        assert_eq!(
            normalize_cjk_translation_punctuation(input),
            expected,
            "multi-space headings, lists, and tab blockquotes must keep structural whitespace"
        );
    }

    #[test]
    fn blockquote_fences_are_protected_across_unwrap_specs_and_hard_breaks() {
        let bq_fence = "Intro\n> ```rust\n>let x = 1;\n> @decorator\n>\n> let y = 2;\n> ```\nOutro";
        assert_eq!(
            unwrap_comment_soft_newlines(bq_fence),
            bq_fence,
            "unwrap must keep spaceless and blank lines inside blockquote fence verbatim"
        );
        assert_eq!(
            format_markdown_hard_breaks(bq_fence),
            "Intro  \n> ```rust\n>let x = 1;\n> @decorator\n>\n> let y = 2;\n> ```\nOutro",
            "hard breaks must not append trailing spaces inside blockquote fence"
        );

        for mode in [LineSplitMode::PerLine, LineSplitMode::DoxygenOnly] {
            let mut texts = Vec::new();
            let specs = build_line_specs(bq_fence, mode, &mut texts);
            assert_eq!(
                texts,
                vec!["Intro", "Outro"],
                "mode must exclude blockquote-fenced code and @decorator from MT payload"
            );
            assert!(
                specs.iter().any(|s| matches!(s, LineSpec::Verbatim(_))),
                "blockquote-fenced lines must be marked Verbatim"
            );
        }

        let unclosed = "> > ```rust\n> > let inner = 1;\n> outer quote\ncontinues here.";
        assert_eq!(
            unwrap_comment_soft_newlines(unclosed),
            "> > ```rust\n> > let inner = 1;\n> outer quote continues here.",
            "exiting nested blockquote depth terminates unclosed fence before outer quote"
        );
        let mut u_texts = Vec::new();
        let _ = build_line_specs(unclosed, LineSplitMode::PerLine, &mut u_texts);
        assert_eq!(
            u_texts,
            vec!["> outer quote", "continues here."],
            "outer quote after exited nested blockquote fence remains translatable"
        );
    }

    #[test]
    fn link_dest_and_span_skip_escaped_parens_and_stop_at_cr() {
        let escaped_close = "[fn](https://example.com/a\\)b) ：说明";
        assert_eq!(
            normalize_cjk_translation_punctuation(escaped_close),
            "[fn](https://example.com/a\\)b)：说明",
            "escaped ) inside link destination must stay part of the link"
        );
        let escaped_open = "[fn](https://example.com/a\\(b) ：说明";
        assert_eq!(
            normalize_cjk_translation_punctuation(escaped_open),
            "[fn](https://example.com/a\\(b)：说明",
            "escaped ( inside link destination must not unbalance paren depth"
        );
        let escaped_backslash = "[fn](https://example.com/a\\\\) ：说明";
        assert_eq!(
            normalize_cjk_translation_punctuation(escaped_backslash),
            "[fn](https://example.com/a\\\\)：说明",
            "escaped backslash before ) must still close link destination"
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 [fn](https://example.com/a\\)b)进行初始化")
                .as_deref(),
            Some("（如 [fn](https://example.com/a\\)b)）进行初始化"),
            "repair_unclosed_cjk_open_paren must skip link destinations containing escaped parens"
        );
        assert_eq!(
            skip_markdown_link_dest(b"](https://example.com/a\rb)", 0),
            None,
            "standalone CR must terminate link destination scanning"
        );
        assert_eq!(
            skip_code_or_link_span("[foo\rbar](https://example.com)", 0),
            None,
            "standalone CR must terminate link label scanning"
        );
        assert_eq!(
            skip_code_or_link_span("[foo][bar\rbaz]", 0),
            Some(5),
            "standalone CR in reference label must not consume across line break"
        );
    }

    #[test]
    fn unwrap_preserves_backslash_hard_breaks_and_hard_breaks_does_not_double_spaces() {
        assert_eq!(
            unwrap_comment_soft_newlines("First line\\\nSecond line"),
            "First line\\\nSecond line",
            "CommonMark odd trailing backslash must preserve hard break"
        );
        assert_eq!(
            unwrap_comment_soft_newlines("First line\\\\\nSecond line"),
            "First line\\\\ Second line",
            "even trailing backslashes are escaped literal backslashes, not a hard break"
        );
        assert_eq!(
            unwrap_comment_soft_newlines("First line\\\\\\\nSecond line"),
            "First line\\\\\\\nSecond line",
            "3 trailing backslashes end in a hard break"
        );
        assert_eq!(
            format_markdown_hard_breaks("Line one  \nLine two").as_ref(),
            "Line one  \nLine two",
            "existing two-space hard break must not be doubled to four spaces"
        );
    }

    #[test]
    fn wrap_zero_width_is_unlimited_and_unassigned_codepoints_respect_width_cap() {
        let wide_line = "a".repeat(120);
        let multi = format!("{wide_line}\nsecond line");
        assert_eq!(
            wrap_to_lines_full(&multi, 0, 4),
            vec![wide_line.clone(), "second line".to_owned()],
            "max_cols == 0 must disable column wrapping and only split on explicit newlines"
        );
        assert_eq!(
            wrap_to_lines_full(&wide_line, 0, 4),
            vec![wide_line],
            "single >80-column line with max_cols == 0 must remain on one line"
        );

        assert_eq!(
            char_display_width('\u{1AFF}'),
            1,
            "U+1AFF is unassigned width-1 in unicode-width"
        );
        assert_eq!(
            char_display_width('\u{20FF}'),
            1,
            "U+20FF is unassigned width-1 in unicode-width"
        );
        let unassigned_trunc = truncate_single_line("12345678\u{1AFF}\u{20FF}\u{1AFF}", 8);
        assert_eq!(
            unassigned_trunc, "1234567…",
            "width-1 unassigned codepoints must not bypass max_cols truncation"
        );
        let unassigned_wrap =
            wrap_to_lines_full(&format!("{}\u{1AFF}\u{20FF}", "a".repeat(12)), 12, 3);
        assert_eq!(
            unassigned_wrap,
            vec!["aaaaaaaaaaaa".to_owned(), "\u{1AFF}\u{20FF}".to_owned()],
            "width-1 unassigned codepoints must wrap cleanly at max_cols"
        );
    }

    #[test]
    fn collect_block_translation_skips_verbatim_after_missing_and_consumes_slots() {
        let block = "First line\n```rust\nlet x = 1;\n```\n\nSecond line";
        let mut texts = Vec::new();
        let specs = build_line_specs(block, LineSplitMode::PerLine, &mut texts);
        assert_eq!(texts, vec!["First line", "Second line"]);
        let mut iter = vec![
            None,
            Some(BatchTranslateItem {
                text: "第二行".to_owned(),
                provider_id: "mock".to_owned(),
                from_cache: false,
                skipped: false,
            }),
            Some(BatchTranslateItem {
                text: "下一个块".to_owned(),
                provider_id: "mock".to_owned(),
                from_cache: false,
                skipped: false,
            }),
        ]
        .into_iter();
        assert_eq!(collect_block_translation(block, &specs, &mut iter), None);
        assert_eq!(
            iter.next().flatten().map(|i| i.text),
            Some("下一个块".to_owned()),
            "must still consume all batch slots when Verbatim/VerbatimBlank follow a missing item"
        );
    }

    fn mock_batch_item(text: &str) -> BatchTranslateItem {
        BatchTranslateItem {
            text: text.to_owned(),
            provider_id: "mock".to_owned(),
            from_cache: false,
            skipped: false,
        }
    }

    fn mock_skipped_item(text: &str) -> BatchTranslateItem {
        BatchTranslateItem {
            text: text.to_owned(),
            provider_id: "mock".to_owned(),
            from_cache: false,
            skipped: true,
        }
    }

    #[test]
    fn standard_batch_request_maps_skip_target_lang_policy() {
        let mut cfg = ZedConfig::default();
        cfg.languages.skip_if_target_lang = true;
        let skip_req = standard_batch_request(vec!["hello".to_owned()], &cfg);
        assert_eq!(skip_req.items, vec!["hello"]);
        assert_eq!(skip_req.source_lang, None);
        assert_eq!(skip_req.target_lang, None);
        assert_eq!(skip_req.skip_target_lang, SkipTargetLang::Enabled);
        assert_eq!(skip_req.mode, TranslateMode::Standard);

        cfg.languages.skip_if_target_lang = false;
        let keep_req = standard_batch_request(vec!["你好".to_owned()], &cfg);
        assert_eq!(keep_req.skip_target_lang, SkipTargetLang::Disabled);
    }

    #[tokio::test]
    async fn translate_batch_partial_items_handles_complete_rate_limited_and_error() {
        use serde_json::json;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "已缓存条目" } }]
            })))
            .mount(&mock)
            .await;

        let (cfg, engine) = crate::test_support::make_test_engine(format!("{}/v1", mock.uri()));
        let complete = translate_batch_partial_items(
            &engine,
            vec!["Cached entry".to_owned()],
            &cfg,
            CancellationToken::new(),
            "test",
        )
        .await
        .expect("complete outcome");
        assert_eq!(complete.len(), 1);
        assert_eq!(
            complete[0].as_ref().map(|item| item.text.as_str()),
            Some("已缓存条目")
        );

        // Rate-limited batch preserves cached slot and returns None for uncached slot.
        mock.reset().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "60"))
            .mount(&mock)
            .await;
        let partial = translate_batch_partial_items(
            &engine,
            vec!["Cached entry".to_owned(), "Uncached entry".to_owned()],
            &cfg,
            CancellationToken::new(),
            "test",
        )
        .await
        .expect("partial outcome on 429");
        assert_eq!(partial.len(), 2);
        assert_eq!(
            partial[0].as_ref().map(|item| item.text.as_str()),
            Some("已缓存条目")
        );
        assert!(partial[1].is_none(), "uncached item must be None on 429");

        // Fatal upstream 500 yields None.
        let mock_err = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&mock_err)
            .await;
        let (err_cfg, err_engine) =
            crate::test_support::make_test_engine(format!("{}/v1", mock_err.uri()));
        assert!(
            translate_batch_partial_items(
                &err_engine,
                vec!["Fatal failure".to_owned()],
                &err_cfg,
                CancellationToken::new(),
                "test",
            )
            .await
            .is_none(),
            "fatal upstream error must return None"
        );

        // Pre-cancelled token yields None.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(
            translate_batch_partial_items(
                &err_engine,
                vec!["Cancelled item".to_owned()],
                &err_cfg,
                cancelled,
                "test",
            )
            .await
            .is_none(),
            "pre-cancelled request must return None"
        );
    }

    #[test]
    fn has_backslash_hard_break_counts_trailing_run_parity() {
        assert!(!has_backslash_hard_break(""));
        assert!(!has_backslash_hard_break("plain text"));
        assert!(!has_backslash_hard_break("mid\\slash"));
        assert!(has_backslash_hard_break("\\"));
        assert!(!has_backslash_hard_break("\\\\"));
        assert!(has_backslash_hard_break("\\\\\\"));
        assert!(!has_backslash_hard_break("\\\\\\\\"));
        assert!(has_backslash_hard_break("line\\"));
        assert!(!has_backslash_hard_break("line\\\\"));
        assert!(has_backslash_hard_break("line\\\\\\"));
    }

    #[test]
    fn format_hover_markdown_handles_multiline_fences_and_all_display_modes() {
        let orig = "Line 1  \nLine 2\n\n```rust\nlet x = 1;\n```";
        let trans = "第一行  \n第二行\n\n```rust\nlet x = 1;\n```";
        assert_eq!(
            format_hover_markdown(orig, Cow::Borrowed(trans), HoverDisplayMode::Replace),
            trans
        );
        assert_eq!(
            format_hover_markdown(orig, Cow::Borrowed(trans), HoverDisplayMode::AppendBelow),
            format!("{orig}\n\n---\n\n{trans}")
        );
        assert_eq!(
            format_hover_markdown(orig, Cow::Borrowed(trans), HoverDisplayMode::PrependAbove),
            format!("{trans}\n\n---\n\n{orig}")
        );
        assert_eq!(
            format_hover_markdown(
                "",
                Cow::Owned("仅译文".to_owned()),
                HoverDisplayMode::AppendBelow
            ),
            "\n\n---\n\n仅译文"
        );
    }

    #[test]
    fn strip_blockquote_markers_covers_tight_nesting_tabs_empty_lines_and_zero_depth() {
        let cases = [
            ("", usize::MAX, "", "", 0_usize),
            ("plain", usize::MAX, "", "plain", 0),
            ("  plain", usize::MAX, "", "  plain", 0),
            ("> hello", 0, "", "> hello", 0),
            (">>>text", usize::MAX, ">>>", "text", 3),
            (">>>text", 2, ">>", ">text", 2),
            (">\tcode", usize::MAX, ">", "\tcode", 1),
            ("> \tcode", usize::MAX, "> ", "\tcode", 1),
            (">  text", usize::MAX, "> ", " text", 1),
            (">", usize::MAX, ">", "", 1),
            ("> ", usize::MAX, "> ", "", 1),
            ("   >", usize::MAX, "   >", "", 1),
            ("> >", usize::MAX, "> >", "", 2),
            ("> > ", usize::MAX, "> > ", "", 2),
            (" >  >   > nested", usize::MAX, " >  >   > ", "nested", 3),
        ];
        for (line, max_depth, exp_prefix, exp_rest, exp_depth) in cases {
            let (prefix, rest, depth) = strip_blockquote_markers(line, max_depth);
            assert_eq!(
                (prefix, rest, depth),
                (exp_prefix, exp_rest, exp_depth),
                "unexpected strip_blockquote_markers for {line:?} max_depth={max_depth}"
            );
            assert_eq!(
                format!("{prefix}{rest}"),
                line,
                "prefix + rest must partition input line"
            );
        }

        assert_eq!(strip_n_blockquote_markers("> > code", 2), Some("code"));
        assert_eq!(strip_n_blockquote_markers("> > code", 1), Some("> code"));
        assert_eq!(strip_n_blockquote_markers("> code", 2), None);
        assert_eq!(strip_n_blockquote_markers("    > code", 1), None);
    }

    #[test]
    fn opening_fence_and_closing_fence_enforce_commonmark_rules() {
        assert_eq!(opening_fence("```"), Some(('`', 3)));
        assert_eq!(opening_fence("   ````rust info"), Some(('`', 4)));
        assert_eq!(opening_fence("~~~"), Some(('~', 3)));
        assert_eq!(opening_fence("  ~~~~py ~tilde~ `tick`"), Some(('~', 4)));
        assert_eq!(opening_fence("``"), None, "2 backticks is not a fence");
        assert_eq!(opening_fence("~~"), None, "2 tildes is not a fence");
        assert_eq!(
            opening_fence("    ~~~"),
            None,
            "4 spaces rejects tilde fence"
        );
        assert_eq!(opening_fence("\t```"), None, "tab indent rejects fence");
        assert_eq!(
            opening_fence("```rust `backtick`"),
            None,
            "backtick fence forbids backtick in info string"
        );

        assert!(is_closing_fence("```", '`', 3));
        assert!(is_closing_fence("   ````  \t ", '`', 3));
        assert!(is_closing_fence("~~~~~ \t", '~', 4));
        assert!(
            !is_closing_fence("~~~", '`', 3),
            "tilde must not close backtick fence"
        );
        assert!(
            !is_closing_fence("```", '~', 3),
            "backtick must not close tilde fence"
        );
        assert!(
            !is_closing_fence("```", '`', 4),
            "shorter fence must not close longer opener"
        );
        assert!(
            !is_closing_fence("```rust", '`', 3),
            "closing fence cannot carry an info string"
        );
        assert!(
            !is_closing_fence("~~~ end", '~', 3),
            "closing tilde fence cannot carry trailing text"
        );
        assert!(
            !is_closing_fence("    ~~~", '~', 3),
            "4-space indented closing fence is rejected"
        );
        assert!(
            !is_closing_fence("\t```", '`', 3),
            "tab-indented closing fence is rejected"
        );
    }

    fn fence_step_label(step: FenceStep) -> &'static str {
        match step {
            FenceStep::Outside => "Outside",
            FenceStep::Opened => "Opened",
            FenceStep::Inside => "Inside",
            FenceStep::Closed => "Closed",
        }
    }

    #[test]
    fn fence_state_tracks_top_level_backtick_and_tilde_fences() {
        assert!(matches!(
            opening_fence_with_scope("````rust"),
            Some(('`', 4, FenceScope::TopLevel))
        ));
        assert!(matches!(
            opening_fence_with_scope(" > ~~~py"),
            Some(('~', 3, FenceScope::Blockquote(1)))
        ));
        assert!(matches!(
            opening_fence_with_scope("> > ```"),
            Some(('`', 3, FenceScope::Blockquote(2)))
        ));

        let mut backtick = FenceState::default();
        assert_eq!(fence_step_label(backtick.step("plain")), "Outside");
        assert_eq!(fence_step_label(backtick.step("````rust")), "Opened");
        assert_eq!(fence_step_label(backtick.step("```")), "Inside");
        assert_eq!(fence_step_label(backtick.step("~~~~")), "Inside");
        assert_eq!(fence_step_label(backtick.step("````extra")), "Inside");
        assert_eq!(fence_step_label(backtick.step("    ````")), "Inside");
        assert_eq!(fence_step_label(backtick.step("  ````` \t")), "Closed");
        assert_eq!(fence_step_label(backtick.step("after")), "Outside");

        let mut tilde = FenceState::default();
        assert_eq!(fence_step_label(tilde.step(" ~~~txt ~info~")), "Opened");
        assert_eq!(fence_step_label(tilde.step("```")), "Inside");
        assert_eq!(fence_step_label(tilde.step("~~~info")), "Inside");
        assert_eq!(fence_step_label(tilde.step("~~~~")), "Closed");
        assert_eq!(fence_step_label(tilde.step("outside")), "Outside");

        let mut unclosed = FenceState::default();
        assert_eq!(fence_step_label(unclosed.step("```")), "Opened");
        assert_eq!(fence_step_label(unclosed.step("still inside")), "Inside");
        assert!(
            unclosed.active.is_some(),
            "unclosed fence must remain active until EOF"
        );
    }

    #[test]
    fn fence_state_handles_blockquote_depths_early_exit_and_reopen() {
        let mut depth1 = FenceState::default();
        assert_eq!(fence_step_label(depth1.step("> ```rust")), "Opened");
        assert_eq!(
            fence_step_label(depth1.step("> > deeper stays inside")),
            "Inside"
        );
        assert_eq!(
            fence_step_label(depth1.step("> > ```")),
            "Inside",
            "deeper blockquote closer must not close depth-1 fence"
        );
        assert_eq!(fence_step_label(depth1.step("> ```")), "Closed");
        assert_eq!(fence_step_label(depth1.step("> prose")), "Outside");

        let mut drop_exit = FenceState::default();
        assert_eq!(fence_step_label(drop_exit.step("> > ````")), "Opened");
        assert_eq!(fence_step_label(drop_exit.step("> > code")), "Inside");
        assert_eq!(
            fence_step_label(drop_exit.step("> outer prose")),
            "Outside",
            "dropping from depth 2 to depth 1 must exit fence"
        );

        let mut drop_and_reopen = FenceState::default();
        assert_eq!(fence_step_label(drop_and_reopen.step("> > ```")), "Opened");
        assert_eq!(
            fence_step_label(drop_and_reopen.step("> ~~~python")),
            "Opened",
            "exiting depth-2 fence on a depth-1 opener must open the new fence immediately"
        );
        assert_eq!(
            fence_step_label(drop_and_reopen.step("> def f(): pass")),
            "Inside"
        );
        assert_eq!(fence_step_label(drop_and_reopen.step("> ~~~")), "Closed");
        assert_eq!(fence_step_label(drop_and_reopen.step("plain")), "Outside");
    }

    #[test]
    fn blockquote_tilde_and_nested_fences_protected_across_pipelines() {
        let input = "Intro\n> > ~~~~rust\n> > ~~~\n> > let x = 1;\n> > @param not_doxygen\n> > ~~~~~\n> outer line\nwrapped here.";
        assert_eq!(
            unwrap_comment_soft_newlines(input),
            "Intro\n> > ~~~~rust\n> > ~~~\n> > let x = 1;\n> > @param not_doxygen\n> > ~~~~~\n> outer line wrapped here.",
            "nested depth-2 tilde fence must ignore shorter ~~~ and protect body"
        );
        assert_eq!(
            format_markdown_hard_breaks(input),
            "Intro  \n> > ~~~~rust\n> > ~~~\n> > let x = 1;\n> > @param not_doxygen\n> > ~~~~~\n> outer line  \nwrapped here.",
            "hard breaks must leave depth-2 blockquote tilde fence untouched"
        );
        for mode in [LineSplitMode::PerLine, LineSplitMode::DoxygenOnly] {
            let mut texts = Vec::new();
            let specs = build_line_specs(input, mode, &mut texts);
            assert_eq!(
                texts,
                vec!["Intro", "> outer line", "wrapped here."],
                "nested blockquote tilde fence lines must stay out of translation payload"
            );
            assert_eq!(
                specs
                    .iter()
                    .filter(|s| matches!(s, LineSpec::Verbatim(_)))
                    .count(),
                5,
                "all 5 fence lines must be Verbatim"
            );
        }
    }

    #[test]
    fn split_heading_prefix_and_ordered_list_prefix_len_cover_boundaries() {
        assert_eq!(split_heading_prefix("# H1"), Some(("#", "H1")));
        assert_eq!(split_heading_prefix("######\t  H6"), Some(("######", "H6")));
        assert_eq!(split_heading_prefix("###"), Some(("###", "")));
        assert_eq!(split_heading_prefix("####### Too many"), None);
        assert_eq!(split_heading_prefix(""), None);
        assert_eq!(split_heading_prefix("#nospace"), None);

        assert_eq!(ordered_list_prefix_len("1. item"), Some(3));
        assert_eq!(ordered_list_prefix_len("42) item"), Some(4));
        assert_eq!(ordered_list_prefix_len("9.\titem"), Some(3));
        assert_eq!(ordered_list_prefix_len("1.item"), None);
        assert_eq!(ordered_list_prefix_len("1."), None);
        assert_eq!(ordered_list_prefix_len("a. item"), None);
        assert_eq!(ordered_list_prefix_len(". item"), None);
    }

    #[test]
    fn ends_with_hard_line_break_handles_punctuation_quotes_and_abbreviations() {
        for hard in [
            "Done.",
            "Really!",
            "Why?",
            "Note:",
            "Semi;",
            "句号。",
            "感叹！",
            "疑问？",
            "冒号：",
            "分号；",
            "Quoted.\"",
            "Bracketed!)",
            "Chinese。”",
            "Title。）",
            "Book。》",
            "Corner。」",
            "Trailing\\",
            "Notify devs.",
            "Apple pie.",
            "Wait etc.!",
        ] {
            assert!(
                ends_with_hard_line_break(hard),
                "expected hard line break for {hard:?}"
            );
        }
        for soft in [
            "plain text",
            "such as e.g.",
            "that is i.e.",
            "items etc.",
            "foo vs.",
            "E.g.",
            "I.e.",
            "escaped\\\\",
        ] {
            assert!(
                !ends_with_hard_line_break(soft),
                "expected soft continuation for {soft:?}"
            );
        }
    }

    #[test]
    fn unwrap_comment_soft_newlines_handles_eols_blank_lines_lists_and_doxygen() {
        assert_eq!(
            unwrap_comment_soft_newlines("First\r\nsecond.\r\n   \t  \r\nThird\r\nfourth"),
            "First second.\n\nThird fourth",
            "CRLF and whitespace-only blank lines must unwrap paragraphs cleanly"
        );
        assert_eq!(
            unwrap_comment_soft_newlines("Alpha\rbeta\r\rGamma\rdelta"),
            "Alpha beta\n\nGamma delta",
            "standalone CR and CR-CR paragraph breaks must unwrap cleanly"
        );
        assert_eq!(
            unwrap_comment_soft_newlines(
                "\n\n1. First item\ncontinues here\n2) Second item\n* Star bullet\n+ Plus bullet\n\n\n"
            ),
            "1. First item continues here\n2) Second item\n* Star bullet\n+ Plus bullet",
            "ordered/unordered lists must start blocks while unwrapping continuations"
        );
        assert_eq!(
            unwrap_comment_soft_newlines(
                "\\brief Summary line\ncontinues\n\\\\param x The value\n###### Heading\nAfter heading"
            ),
            "\\brief Summary line continues\n\\\\param x The value\n###### Heading\nAfter heading",
            "backslash Doxygen tags and H6 headings must preserve structure"
        );
    }

    #[test]
    fn split_doxygen_tag_prefix_covers_backslash_jsdoc_nested_braces_and_invalid_dirs() {
        assert_eq!(
            split_doxygen_tag_prefix("  \t\\brief Summary text."),
            Some(("  \t\\brief ", "Summary text."))
        );
        assert_eq!(
            split_doxygen_tag_prefix("\\param count Item count."),
            Some(("\\param count ", "Item count."))
        );
        assert_eq!(
            split_doxygen_tag_prefix("\\tparam KeyType Key type."),
            Some(("\\tparam KeyType ", "Key type."))
        );
        assert_eq!(
            split_doxygen_tag_prefix("\\retval 0 On success."),
            Some(("\\retval 0 ", "On success."))
        );
        assert_eq!(
            split_doxygen_tag_prefix("@exception IoError On disk error."),
            Some(("@exception IoError ", "On disk error."))
        );
        assert_eq!(
            split_doxygen_tag_prefix("@param {Record<string, { a: number }>} cfg Config object."),
            Some((
                "@param {Record<string, { a: number }>} cfg ",
                "Config object."
            ))
        );
        assert_eq!(
            split_doxygen_tag_prefix("@returns {{ ok: boolean }} Result status."),
            Some(("@returns {{ ok: boolean }} ", "Result status."))
        );
        assert_eq!(
            split_doxygen_tag_prefix("@throws {RangeError} err Out of bounds."),
            Some(("@throws {RangeError} err ", "Out of bounds."))
        );
        assert_eq!(
            split_doxygen_tag_prefix("@param[in] src Source."),
            Some(("@param[in] src ", "Source."))
        );
        assert_eq!(
            split_doxygen_tag_prefix("@param[out] dst Dest."),
            Some(("@param[out] dst ", "Dest."))
        );
        assert_eq!(
            split_doxygen_tag_prefix("@param width"),
            Some(("@param width", ""))
        );
        assert_eq!(split_doxygen_tag_prefix("@param[] x bad"), None);
        assert_eq!(split_doxygen_tag_prefix("@param[in!] x bad"), None);
        assert_eq!(
            split_doxygen_tag_prefix("@param[waytoolongdirection] x bad"),
            None
        );
        assert_eq!(split_doxygen_tag_prefix("@foo.bar text"), None);
        assert_eq!(split_doxygen_tag_prefix("@"), None);
        assert_eq!(split_doxygen_tag_prefix("\\"), None);
        assert_eq!(split_doxygen_tag_prefix("plain text"), None);
    }

    #[test]
    fn prepare_comment_block_filters_empty_bare_tags_and_fences() {
        let mut texts = Vec::new();
        assert!(prepare_comment_block("   \n\t ", LineSplitMode::PerLine, &mut texts).is_none());
        assert!(prepare_comment_block("@return", LineSplitMode::PerLine, &mut texts).is_none());
        assert!(
            prepare_comment_block(
                "```rust\nlet x = 1;\n```",
                LineSplitMode::PerLine,
                &mut texts
            )
            .is_none()
        );
        assert_eq!(texts, Vec::<String>::new());

        let (orig, specs) = prepare_comment_block(
            "  Hello\n  world.  ",
            LineSplitMode::DoxygenOnly,
            &mut texts,
        )
        .expect("non-empty comment");
        assert_eq!(orig, "Hello world.");
        assert_eq!(specs.len(), 1);
        assert_eq!(texts, vec!["Hello world."]);
    }

    #[test]
    fn build_line_specs_verbatim_lines_preserves_doxygen_and_fences_across_eols() {
        let text = "\nFirst line\r\n@param foo bar\r\r```rust\nlet x = 1;\n```\n";
        let mut texts = Vec::new();
        let specs = build_line_specs(text, LineSplitMode::VerbatimLines, &mut texts);
        assert_eq!(
            texts,
            vec![
                "First line",
                "@param foo bar",
                "```rust",
                "let x = 1;",
                "```"
            ],
            "VerbatimLines must translate @param and fenced lines verbatim"
        );
        assert!(
            specs.iter().any(|s| matches!(s, LineSpec::VerbatimBlank)),
            "blank line between non-empty lines must emit VerbatimBlank"
        );
        assert!(
            !specs.iter().any(|s| matches!(s, LineSpec::Verbatim(_))),
            "VerbatimLines must never emit Verbatim fence specs"
        );

        let mut single_texts = Vec::new();
        let single_specs = build_line_specs(
            "@param literal",
            LineSplitMode::VerbatimLines,
            &mut single_texts,
        );
        assert_eq!(single_texts, vec!["@param literal"]);
        assert_eq!(single_specs.len(), 1);
    }

    #[test]
    fn build_line_specs_doxygen_only_plain_multiline_and_blank_before_fence() {
        let plain = "Line one.\nLine two.";
        let mut plain_texts = Vec::new();
        let plain_specs = build_line_specs(plain, LineSplitMode::DoxygenOnly, &mut plain_texts);
        assert_eq!(plain_texts, vec![plain]);
        assert_eq!(plain_specs.len(), 1);

        let with_blank = "Intro\n\n```rust\nlet x = 1;\n```";
        let mut fence_texts = Vec::new();
        let fence_specs = build_line_specs(with_blank, LineSplitMode::PerLine, &mut fence_texts);
        assert_eq!(fence_texts, vec!["Intro"]);
        assert!(
            matches!(fence_specs.get(1), Some(LineSpec::VerbatimBlank)),
            "blank line before opening fence must produce VerbatimBlank"
        );

        let single_doxy = "@brief Short summary";
        let mut doxy_texts = Vec::new();
        let doxy_specs = build_line_specs(single_doxy, LineSplitMode::DoxygenOnly, &mut doxy_texts);
        assert_eq!(doxy_texts, vec!["Short summary"]);
        assert_eq!(doxy_specs.len(), 1);
    }

    #[test]
    fn collect_block_translation_handles_skipped_empty_unchanged_and_multi_block_alignment() {
        let two_lines = "Line one\nLine two";
        let mut texts = Vec::new();
        let specs = build_line_specs(two_lines, LineSplitMode::PerLine, &mut texts);

        let all_skipped = vec![
            Some(mock_skipped_item("Line one")),
            Some(mock_skipped_item("Line two")),
        ];
        assert_eq!(
            collect_block_translation(two_lines, &specs, &mut all_skipped.into_iter()),
            None,
            "all skipped items must return None"
        );

        let mixed_skip = vec![
            Some(mock_skipped_item("Ignored text")),
            Some(mock_batch_item("第二行")),
        ];
        assert_eq!(
            collect_block_translation(two_lines, &specs, &mut mixed_skip.into_iter()).as_deref(),
            Some("Line one\n第二行"),
            "skipped line must keep original body alongside translated sibling"
        );

        let empty_translation = vec![Some(mock_batch_item("   ")), Some(mock_batch_item(""))];
        assert_eq!(
            collect_block_translation(two_lines, &specs, &mut empty_translation.into_iter()),
            None,
            "whitespace-only translations must fall back to original and emit None"
        );

        assert_eq!(
            collect_block_translation(two_lines, &specs, &mut std::iter::empty()),
            None,
            "exhausted iterator must return None cleanly"
        );

        // 3-slot block with middle None followed by a 1-slot block.
        let three_lines = "@brief A\n@deprecated\n@param x B\n@return C";
        let mut b1_texts = Vec::new();
        let b1_specs = build_line_specs(three_lines, LineSplitMode::PerLine, &mut b1_texts);
        assert_eq!(b1_texts, vec!["A", "B", "C"]);
        let b2_text = "Block two";
        let mut b2_texts = Vec::new();
        let b2_specs = build_line_specs(b2_text, LineSplitMode::PerLine, &mut b2_texts);

        let mut iter = vec![
            Some(mock_batch_item("甲")),
            None,
            Some(mock_batch_item("丙")),
            Some(mock_batch_item("第二块")),
        ]
        .into_iter();
        assert_eq!(
            collect_block_translation(three_lines, &b1_specs, &mut iter),
            None,
            "partial None in middle slot must drop block 1"
        );
        assert_eq!(
            collect_block_translation(b2_text, &b2_specs, &mut iter).as_deref(),
            Some("第二块"),
            "block 2 must receive its exact slot without cross-block shift"
        );
    }

    #[test]
    fn skip_inline_code_span_and_markdown_link_dest_cover_edge_cases() {
        assert_eq!(skip_inline_code_span(b"`a` rest", 0), Some(3));
        assert_eq!(skip_inline_code_span(b"``a ` b ``` c`` end", 0), Some(15));
        assert_eq!(skip_inline_code_span(b"```unclosed", 0), None);
        assert_eq!(skip_inline_code_span(b"not code", 0), None);

        assert_eq!(
            skip_markdown_link_dest(b"](https://example.com/a_(b_(c))) tail", 0),
            Some(32)
        );
        assert_eq!(
            skip_markdown_link_dest(b"](https://example.com/\\(\\)\\\\) tail", 0),
            Some(29)
        );
        assert_eq!(
            skip_markdown_link_dest(b"](https://example.com/a\nb)", 0),
            None
        );
        assert_eq!(skip_markdown_link_dest(b"](unclosed", 0), None);
        assert_eq!(skip_markdown_link_dest(b"[not_dest](url)", 0), None);
    }

    #[test]
    fn fix_cjk_markdown_emphasis_trims_inner_spaces_skips_links_and_triple_stars() {
        assert_eq!(fix_cjk_markdown_emphasis("** 示例 **"), "**示例**");
        assert_eq!(
            fix_cjk_markdown_emphasis("使用** （重要） **功能"),
            "使用 **（重要）** 功能"
        );
        assert_eq!(fix_cjk_markdown_emphasis("**粗体 **。"), "**粗体**。");
        assert!(
            matches!(
                fix_cjk_markdown_emphasis("***重要*** 与 ****"),
                Cow::Borrowed("***重要*** 与 ****")
            ),
            "triple and quadruple asterisk runs must stay untouched and borrowed"
        );
        assert!(
            matches!(
                fix_cjk_markdown_emphasis("[link](https://example.com/**示例：**测试)"),
                Cow::Borrowed(_)
            ),
            "bold markers inside link destination must stay untouched"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("说明 ** 粗体 ** 文本"),
            "说明 **粗体** 文本",
            "isolated ** with odd remaining count and spaced closer opens bold"
        );
        assert!(
            matches!(
                fix_cjk_markdown_emphasis("前文 **未闭合"),
                Cow::Borrowed("前文 **未闭合")
            ),
            "unclosed ** at EOF must borrow unchanged"
        );
    }

    #[test]
    fn normalize_cjk_translation_punctuation_covers_all_punct_crlf_and_paren_repair_edges() {
        assert_eq!(
            normalize_cjk_translation_punctuation(
                "甲 ， 乙 。 （ 丙 ） 【 丁 】 《 戊 》 ； ： 、 ！ ？ “ 引 ” ‘ 单 ’ 「 角 」 『 双 』"
            ),
            "甲，乙。 （丙） 【丁】 《戊》；：、！？ “引” ‘单’ 「角」 『双』"
        );
        assert_eq!(
            normalize_cjk_translation_punctuation("注意：  \r\n下一行\r提示： \r末行"),
            "注意：  \r\n下一行\r提示： \r末行",
            "spaces immediately before CRLF or standalone CR must be preserved"
        );
        assert_eq!(
            normalize_cjk_translation_punctuation("前文\r- ”项”\r> ## ”题”"),
            "前文\r- ”项”\r> ## ”题”",
            "structural Markdown prefixes after standalone CR must keep space"
        );

        assert_eq!(
            repair_unclosed_cjk_open_paren("（比如：`foo` 或 `bar`继续").as_deref(),
            Some("（比如：`foo` 或 `bar`）继续")
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（诸如 `a` 及 `b`, `c`说明").as_deref(),
            Some("（诸如 `a` 及 `b`, `c`）说明")
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("`（` （如 `foo`继续").as_deref(),
            Some("`（` （如 `foo`）继续"),
            "fullwidth paren inside code span must not throw off paren balance"
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 [a][b\\]c] 和 [`x]`]进行").as_deref(),
            Some("（如 [a][b\\]c] 和 [`x]`]）进行"),
            "escaped bracket in ref link and code span in label must parse cleanly"
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（如 `a` （如 `b`"),
            None,
            "multiple unclosed fullwidth parens must not guess"
        );
        assert_eq!(
            repair_unclosed_cjk_open_paren("（普通未闭合说明"),
            None,
            "unclosed paren without example intro must not be altered"
        );
    }

    #[test]
    fn truncate_single_line_covers_narrow_widths_odd_cjk_skin_tone_and_join_boundary() {
        for narrow in [1_usize, 2, 3, 7] {
            assert_eq!(
                truncate_single_line("12345678", narrow),
                "12345678",
                "narrow width {narrow} clamps to 8 columns"
            );
            assert_eq!(
                truncate_single_line("123456789", narrow),
                "1234567…",
                "narrow width {narrow} truncates at 8-column floor"
            );
        }

        // Odd width 9 with CJK double-width chars.
        assert_eq!(truncate_single_line("一二三四a", 9), "一二三四a");
        assert_eq!(truncate_single_line("一二三四ab", 9), "一二三四…");
        assert_eq!(truncate_single_line("一二三四五", 9), "一二三四…");

        // Fitzpatrick skin-tone modifiers have display width 0.
        for modifier in '\u{1F3FB}'..='\u{1F3FF}' {
            assert_eq!(
                char_display_width(modifier),
                0,
                "skin-tone modifier {modifier:?} must have width 0"
            );
        }
        assert_eq!(
            truncate_single_line("123456👍\u{1F3FD}", 8),
            "123456👍\u{1F3FD}"
        );
        assert_eq!(truncate_single_line("123456👍\u{1F3FD}x", 8), "123456…");

        // Join space between lines exceeding effective_max triggers clean truncation.
        assert_eq!(truncate_single_line("12345678\nmore", 8), "1234567…");
        assert_eq!(truncate_single_line("123456   more", 8), "123456…");
        assert_eq!(
            truncate_single_line("one\r\ntwo\rthree", 0),
            "one two three"
        );
    }

    #[test]
    fn wrap_to_lines_full_covers_narrow_widths_odd_cjk_tabs_eols_and_skin_tone() {
        for narrow in [1_usize, 2, 3, 11] {
            assert_eq!(
                wrap_to_lines_full("123456789012xy", narrow, 3),
                vec!["123456789012", "xy"],
                "narrow wrap width {narrow} clamps to 12 columns"
            );
        }

        // Odd width 13 with CJK double-width chars (6 CJK = 12 cols, 7th CJK wraps).
        assert_eq!(
            wrap_to_lines_full("一二三四五六七八", 13, 3),
            vec!["一二三四五六", "七八"]
        );

        // Tabs normalize to spaces, leading continuation whitespace is trimmed.
        assert_eq!(
            wrap_to_lines_full("123456789012\t   next", 12, 3),
            vec!["123456789012", "next"]
        );

        // Skin-tone modifier stays attached without consuming extra columns.
        assert_eq!(
            wrap_to_lines_full("1234567890👍\u{1F3FD}end", 12, 3),
            vec!["1234567890👍\u{1F3FD}", "end"]
        );

        // Explicit CRLF / CR newlines, blank lines, and overflow triggered by newline count.
        assert_eq!(
            wrap_to_lines_full("first\r\n\r\nsecond\rthird\rfourth", 80, 2),
            vec!["first", "second third fourth"]
        );
        assert_eq!(
            wrap_to_lines_full("first\n\n\nsecond", 80, 2),
            vec!["first", "second"],
            "blank lines after reaching max_lines must not prepend a leading space"
        );
        assert_eq!(wrap_to_lines_full("", 20, 4), Vec::<String>::new());
        assert_eq!(
            wrap_to_lines_full("   \r\n\t  ", 20, 4),
            Vec::<String>::new()
        );

        // Multi-ZWJ family emoji and combining mark right at wrap boundary stay intact.
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
        assert_eq!(
            wrap_to_lines_full(&format!("1234567890{family}tail"), 12, 3),
            vec![format!("1234567890{family}"), "tail".to_owned()],
            "multi-ZWJ family emoji at wrap boundary must keep width 2 without splitting"
        );
        assert_eq!(
            truncate_single_line(&format!("123456{family}"), 8),
            format!("123456{family}"),
            "multi-ZWJ family emoji fits exact 8-column budget"
        );
        assert_eq!(
            wrap_to_lines_full("12345678901e\u{0301}tail", 12, 3),
            vec!["12345678901e\u{0301}", "tail"],
            "combining accent at exact wrap boundary must stay with its base character"
        );
    }

    #[test]
    fn unwrap_borrows_already_clean_multiline_and_handles_lazy_blockquote_and_unclosed_fence_breaks()
     {
        let already_clean = "First sentence.\n\nSecond sentence.";
        assert!(
            matches!(
                unwrap_comment_soft_newlines(already_clean),
                Cow::Borrowed("First sentence.\n\nSecond sentence.")
            ),
            "already-unwrapped multiline text must borrow without allocating"
        );
        assert_eq!(
            unwrap_comment_soft_newlines("> quoted line\ncontinues here\n> quoted end.\nnext line"),
            "> quoted line continues here\n> quoted end.\nnext line"
        );
        assert_eq!(
            unwrap_comment_soft_newlines("para one\n>\npara two"),
            "para one\n>\npara two"
        );

        assert_eq!(
            format_markdown_hard_breaks("line1\r\nline2\rline3\r\n\r\nline4").as_ref(),
            "line1  \nline2  \nline3\n\nline4",
            "CRLF and standalone CR must normalize cleanly with hard breaks"
        );
        assert_eq!(
            format_markdown_hard_breaks("Before\n```rust\nlet a = 1;\nlet b = 2;").as_ref(),
            "Before  \n```rust\nlet a = 1;\nlet b = 2;",
            "unclosed fence must protect all remaining lines to EOF"
        );
        assert_eq!(
            format_markdown_hard_breaks("> > ```rust\n> > let x = 1;\n> after1\n> after2").as_ref(),
            "> > ```rust\n> > let x = 1;\n> after1  \n> after2",
            "resuming prose after exited nested blockquote fence must restore hard breaks"
        );
    }

    #[test]
    fn split_doxygen_handles_type_typedef_tabs_and_unclosed_jsdoc_braces() {
        assert_eq!(
            split_doxygen_tag_prefix("@type {number} Total count."),
            Some(("@type {number} ", "Total count."))
        );
        assert_eq!(
            split_doxygen_tag_prefix("@typedef {Object} Foo Bar"),
            Some(("@typedef {Object} ", "Foo Bar"))
        );
        assert_eq!(
            split_doxygen_tag_prefix("@param\t{string}\tname\tUser name."),
            Some(("@param\t{string}\tname\t", "User name."))
        );
        assert_eq!(
            split_doxygen_tag_prefix("@param {unclosed desc here"),
            Some(("@param {unclosed ", "desc here")),
            "unclosed JSDoc brace must degrade cleanly without panicking"
        );
    }

    #[test]
    fn emphasis_and_punct_normalizers_handle_unclosed_backtick_and_clean_code_span_borrowing() {
        assert_eq!(
            fix_cjk_markdown_emphasis("prefix ` **示例：**使用"),
            "prefix ` **示例：** 使用",
            "unclosed literal backtick must not swallow subsequent bold delimiter repair"
        );
        assert!(
            matches!(
                normalize_cjk_translation_punctuation("保留 `a ： b`"),
                Cow::Borrowed("保留 `a ： b`")
            ),
            "CJK punctuation spaces only inside code spans must return Cow::Borrowed"
        );
        assert!(
            matches!(
                normalize_cjk_translation_punctuation("保留 [link](https://example.com/a ： b)"),
                Cow::Borrowed("保留 [link](https://example.com/a ： b)")
            ),
            "CJK punctuation spaces only inside link destination must return Cow::Borrowed"
        );
    }
}
