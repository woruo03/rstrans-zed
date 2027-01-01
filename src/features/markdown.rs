//! `CommonMark`, blockquote/fence tracking, and `Doxygen`/`JSDoc` line parsing helpers.

use std::borrow::Cow;

use rstrans_extract::split_lines_all_eols;

/// Return `true` when `s` ends with an odd number of backslashes (`CommonMark` hard break).
pub(crate) fn has_backslash_hard_break(s: &str) -> bool {
    s.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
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

/// Strip exactly `required_depth` `CommonMark` §5.1 blockquote markers from `line`, returning the
/// remaining line content when at least `required_depth` markers are present.
pub(crate) fn strip_n_blockquote_markers(line: &str, required_depth: usize) -> Option<&str> {
    let (_, rest, depth) = strip_blockquote_markers(line, required_depth);
    (depth == required_depth).then_some(rest)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FenceScope {
    TopLevel,
    Blockquote(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FenceStep {
    Outside,
    Opened,
    Inside,
    Closed,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct FenceState {
    active: Option<(char, usize, FenceScope)>,
}

pub(super) fn opening_fence_with_scope(line: &str) -> Option<(char, usize, FenceScope)> {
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
    pub(super) fn step(&mut self, line: &str) -> FenceStep {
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

/// Skip a `CommonMark` §6.1 inline code span starting at `pos`, or fall back to skipping the
/// contiguous backtick run when the opening backticks are unmatched.
pub(crate) fn skip_backtick_run_or_span(bytes: &[u8], pos: usize) -> usize {
    skip_inline_code_span(bytes, pos).unwrap_or_else(|| {
        bytes.get(pos..).map_or(pos, |tail| {
            pos + tail.iter().take_while(|&&b| b == b'`').count()
        })
    })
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

/// If `bytes[i]` begins an inline code span (or backtick run) or a Markdown link destination
/// `](...)`, return the byte offset immediately after the skipped span.
pub(super) fn skip_code_or_link_dest(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes.get(i) == Some(&b'`') {
        return Some(skip_backtick_run_or_span(bytes, i));
    }
    skip_markdown_link_dest(bytes, i)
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
pub(super) fn unwrap_comment_soft_newlines(text: &str) -> Cow<'_, str> {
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
        let (_, bq_rest, bq_depth) = strip_blockquote_markers(trimmed, usize::MAX);
        if bq_depth > 0 && bq_rest.trim().is_empty() {
            push_line_sep(&mut out);
            out.push_str(trimmed);
            in_para = false;
            prev_hard_break = false;
            continue;
        }
        let starts_block = bq_depth > 0
            || trimmed
                .strip_prefix(['-', '*', '+'])
                .is_some_and(|rest| rest.starts_with([' ', '\t']))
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn unwrap_comment_soft_newlines_handles_nested_empty_tight_spaceless_blockquotes_and_tab_lists()
    {
        assert_eq!(
            unwrap_comment_soft_newlines("> > Quote\n> >\nPlain text"),
            "> > Quote\n> >\nPlain text",
            "empty nested blockquote marker must not pull following plain paragraph into quote"
        );
        assert_eq!(
            unwrap_comment_soft_newlines("> Quote\n>>\nPlain text"),
            "> Quote\n>>\nPlain text",
            "tight empty nested blockquote marker must separate paragraphs"
        );
        assert_eq!(
            unwrap_comment_soft_newlines(">> Line one\n>> Line two"),
            ">> Line one\n>> Line two",
            "tight nested blockquote lines must stay on separate lines"
        );
        assert_eq!(
            unwrap_comment_soft_newlines(">Line one\n>Line two"),
            ">Line one\n>Line two",
            "spaceless CommonMark blockquote lines must stay on separate lines"
        );
        assert_eq!(
            unwrap_comment_soft_newlines("-\tFirst item\ncontinues\n*\tSecond item\n+\tThird item"),
            "-\tFirst item continues\n*\tSecond item\n+\tThird item",
            "tab-separated unordered list markers must start blocks while unwrapping continuations"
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

    #[test]
    fn fence_state_tracks_top_level_backtick_and_tilde_fences() {
        assert_eq!(
            opening_fence_with_scope("````rust"),
            Some(('`', 4, FenceScope::TopLevel))
        );
        assert_eq!(
            opening_fence_with_scope(" > ~~~py"),
            Some(('~', 3, FenceScope::Blockquote(1)))
        );
        assert_eq!(
            opening_fence_with_scope("> > ```"),
            Some(('`', 3, FenceScope::Blockquote(2)))
        );

        let mut backtick = FenceState::default();
        assert_eq!(backtick.step("plain"), FenceStep::Outside);
        assert_eq!(backtick.step("````rust"), FenceStep::Opened);
        assert_eq!(backtick.step("```"), FenceStep::Inside);
        assert_eq!(backtick.step("~~~~"), FenceStep::Inside);
        assert_eq!(backtick.step("````extra"), FenceStep::Inside);
        assert_eq!(backtick.step("    ````"), FenceStep::Inside);
        assert_eq!(backtick.step("  ````` \t"), FenceStep::Closed);
        assert_eq!(backtick.step("after"), FenceStep::Outside);

        let mut tilde = FenceState::default();
        assert_eq!(tilde.step(" ~~~txt ~info~"), FenceStep::Opened);
        assert_eq!(tilde.step("```"), FenceStep::Inside);
        assert_eq!(tilde.step("~~~info"), FenceStep::Inside);
        assert_eq!(tilde.step("~~~~"), FenceStep::Closed);
        assert_eq!(tilde.step("outside"), FenceStep::Outside);

        let mut unclosed = FenceState::default();
        assert_eq!(unclosed.step("```"), FenceStep::Opened);
        assert_eq!(unclosed.step("still inside"), FenceStep::Inside);
        assert!(
            unclosed.active.is_some(),
            "unclosed fence must remain active until EOF"
        );
    }

    #[test]
    fn fence_state_handles_blockquote_depths_early_exit_and_reopen() {
        let mut depth1 = FenceState::default();
        assert_eq!(depth1.step("> ```rust"), FenceStep::Opened);
        assert_eq!(depth1.step("> > deeper stays inside"), FenceStep::Inside);
        assert_eq!(
            depth1.step("> > ```"),
            FenceStep::Inside,
            "deeper blockquote closer must not close depth-1 fence"
        );
        assert_eq!(depth1.step("> ```"), FenceStep::Closed);
        assert_eq!(depth1.step("> prose"), FenceStep::Outside);

        let mut drop_exit = FenceState::default();
        assert_eq!(drop_exit.step("> > ````"), FenceStep::Opened);
        assert_eq!(drop_exit.step("> > code"), FenceStep::Inside);
        assert_eq!(
            drop_exit.step("> outer prose"),
            FenceStep::Outside,
            "dropping from depth 2 to depth 1 must exit fence"
        );

        let mut drop_and_reopen = FenceState::default();
        assert_eq!(drop_and_reopen.step("> > ```"), FenceStep::Opened);
        assert_eq!(
            drop_and_reopen.step("> ~~~python"),
            FenceStep::Opened,
            "exiting depth-2 fence on a depth-1 opener must open the new fence immediately"
        );
        assert_eq!(drop_and_reopen.step("> def f(): pass"), FenceStep::Inside);
        assert_eq!(drop_and_reopen.step("> ~~~"), FenceStep::Closed);
        assert_eq!(drop_and_reopen.step("plain"), FenceStep::Outside);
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
    fn skip_inline_code_span_and_markdown_link_dest_cover_edge_cases() {
        assert_eq!(skip_inline_code_span(b"`a` rest", 0), Some(3));
        assert_eq!(skip_inline_code_span(b"``a ` b ``` c`` end", 0), Some(15));
        assert_eq!(skip_inline_code_span(b"```unclosed", 0), None);
        assert_eq!(skip_inline_code_span(b"not code", 0), None);
        assert_eq!(skip_backtick_run_or_span(b"```unclosed", 0), 3);
        assert_eq!(
            skip_backtick_run_or_span(b"abc", 99),
            99,
            "out-of-bounds pos must return pos without panicking"
        );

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
}
