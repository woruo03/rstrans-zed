//! Adjacent line-comment merging and block-comment metadata extraction.

use std::ops::Range as ByteRange;

use rstrans_protocol::types::{Position, Range};

use crate::line_index::LineIndex;

/// Syntactic style of a raw extracted comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CommentKind {
    /// Single-line comment prefixed by a marker such as `//`, `///`, `//!`, `#`, `--`, or `;`.
    Line {
        /// Exact comment delimiter prefix (excluding surrounding whitespace).
        prefix: String,
    },
    /// Delimited block comment such as `/* ... */` or `<!-- ... -->`.
    Block {
        /// Opening delimiter (e.g. `"/*"`, `"/**"`, `"<!--"`).
        open: String,
        /// Closing delimiter (e.g. `"*/"`, `"-->"`).
        close: String,
    },
}

/// Unmerged comment span emitted by tree-sitter or the fallback lexer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawComment {
    /// UTF-8 byte range inside the source document (trailing `\r`/`\n` excluded).
    pub(crate) byte_range: ByteRange<usize>,
    /// Zero-based starting line number.
    pub(crate) start_line: u32,
    /// Zero-based ending line number (inclusive).
    pub(crate) end_line: u32,
    /// Comment delimiter style.
    pub(crate) kind: CommentKind,
}

/// Role of a line inside a [`CommentBlock`] for alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentLineRole {
    /// Line holds natural-language comment prose.
    Content,
    /// Line only holds an opening or closing block delimiter (e.g. `/**` or `*/`).
    DelimiterOnly,
}

/// Controls whether adjacent full-line comments are merged into one logical block.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MergeLineComments {
    /// Group adjacent full-line comments sharing indentation and marker prefix.
    #[default]
    Enabled,
    /// Keep every single-line comment as its own independent block.
    Disabled,
}

/// Per-line metadata retained so translated comments map back to exact source lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentLineMeta {
    /// Zero-based source line index.
    pub line: u32,
    /// Comment marker prefix on this line (e.g. `"//"`, `"///"`, `"/*"`, `"*"`).
    pub prefix: String,
    /// Whether this line contains translatable prose or only block delimiters.
    pub role: CommentLineRole,
}

/// Merged logical comment block ready for translation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentBlock {
    /// UTF-16 range covering the entire merged block.
    pub range: Range,
    /// Zero-based starting line index.
    pub start_line: u32,
    /// Zero-based ending line index (inclusive).
    pub end_line: u32,
    /// Extracted natural-language content with comment markers stripped.
    ///
    /// Paragraph breaks from blank comment lines are preserved as `"\n\n"`.
    pub clean_text: String,
    /// Original line-by-line metadata aligned with source lines.
    pub original_lines: Vec<CommentLineMeta>,
}

/// Unquoted string literal span extracted from a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StringSpan {
    /// UTF-16 range of the full literal token.
    pub range: Range,
    /// Literal text with outer quotes/prefixes stripped.
    pub content: String,
}

impl StringSpan {
    pub(crate) fn from_byte_range(
        byte_range: ByteRange<usize>,
        text: &str,
        language_id: &str,
        line_index: &LineIndex,
    ) -> Option<Self> {
        let raw = text.get(byte_range.start..byte_range.end)?;
        if raw.is_empty() {
            return None;
        }
        let content = crate::filter::strip_string_quotes_for_language(raw, language_id).to_owned();
        let range = line_index.byte_range_to_range(byte_range);
        Some(Self { range, content })
    }
}

#[derive(Debug, Clone)]
struct PendingLine<'a> {
    line: u32,
    indent: &'a str,
    prefix: String,
    body: &'a str,
    block_start_pos: Position,
    end_pos: Position,
    placement: LinePlacement,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinePlacement {
    FullLine,
    TrailingInline,
}

/// Merge adjacent single-line comments sharing the same indentation and prefix style.
///
/// Blank comment lines inside a contiguous block are kept as paragraph breaks
/// (`"\n\n"` in `clean_text`). Trailing inline comments attached to code lines
/// are never merged with adjacent lines. Comments containing only whitespace
/// after stripping delimiters are omitted.
#[cfg(test)]
fn merge_comments(
    raw_comments: Vec<RawComment>,
    text: &str,
    line_index: &LineIndex,
) -> Vec<CommentBlock> {
    merge_comments_with_options(raw_comments, text, line_index, MergeLineComments::Enabled)
}

/// Merge (or keep separate) line comments according to `merge_adjacent`.
pub(crate) fn merge_comments_with_options(
    raw_comments: Vec<RawComment>,
    text: &str,
    line_index: &LineIndex,
    merge_adjacent: MergeLineComments,
) -> Vec<CommentBlock> {
    let mut blocks = Vec::new();
    let mut group: Vec<PendingLine<'_>> = Vec::new();

    for raw in raw_comments {
        if raw.start_line == raw.end_line && matches!(raw.kind, CommentKind::Line { .. }) {
            let CommentKind::Line { prefix } = raw.kind else {
                unreachable!("checked Line variant");
            };
            let pending =
                build_pending_line(raw.byte_range, raw.start_line, prefix, text, line_index);
            let can_merge = match (merge_adjacent, group.last()) {
                (MergeLineComments::Enabled, Some(prev)) => {
                    prev.placement == LinePlacement::FullLine
                        && pending.placement == LinePlacement::FullLine
                        && prev.line.checked_add(1) == Some(pending.line)
                        && pending.indent == prev.indent
                        && pending.prefix == prev.prefix
                }
                _ => false,
            };
            if !can_merge {
                flush_line_group(&mut group, &mut blocks);
            }
            group.push(pending);
        } else {
            flush_line_group(&mut group, &mut blocks);
            let maybe_block = match raw.kind {
                CommentKind::Line { .. } => build_block_from_raw(&raw, text, line_index),
                CommentKind::Block { .. } => build_block_comment(&raw, text, line_index),
            };
            if let Some(block) = maybe_block {
                blocks.push(block);
            }
        }
    }

    flush_line_group(&mut group, &mut blocks);

    blocks
}

fn flush_line_group(group: &mut Vec<PendingLine<'_>>, blocks: &mut Vec<CommentBlock>) {
    if let Some(block) = finalize_line_group(group) {
        blocks.push(block);
    }
}

fn compute_line_placement<'a>(
    text: &'a str,
    line_index: &LineIndex,
    start_line: u32,
    start_byte: usize,
    end_byte: usize,
) -> (LinePlacement, &'a str, usize) {
    let line_byte_range = line_index
        .line_byte_range(start_line)
        .unwrap_or(start_byte..end_byte);
    let before_raw = text.get(line_byte_range.start..start_byte).unwrap_or("");
    let (before, content_start) = if start_line == 0
        && let Some(after_bom) = before_raw.strip_prefix('\u{FEFF}')
    {
        (after_bom, line_byte_range.start + '\u{FEFF}'.len_utf8())
    } else {
        (before_raw, line_byte_range.start)
    };
    if before.chars().all(char::is_whitespace) {
        (LinePlacement::FullLine, before, content_start)
    } else {
        (LinePlacement::TrailingInline, "", start_byte)
    }
}

fn build_pending_line<'a>(
    byte_range: ByteRange<usize>,
    line: u32,
    prefix: String,
    text: &'a str,
    line_index: &LineIndex,
) -> PendingLine<'a> {
    let (placement, indent, block_byte_start) =
        compute_line_placement(text, line_index, line, byte_range.start, byte_range.end);
    let block_start_pos = line_index.offset_to_position(block_byte_start);
    let end_pos = line_index.offset_to_position(byte_range.end);
    let raw_slice = text.get(byte_range.start..byte_range.end).unwrap_or("");
    let body = raw_slice
        .strip_prefix(prefix.as_str())
        .unwrap_or(raw_slice)
        .trim();

    PendingLine {
        line,
        indent,
        prefix,
        body,
        block_start_pos,
        end_pos,
        placement,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FenceStatus {
    Outside,
    Opened,
    Inside,
    Closed,
}

#[derive(Default)]
struct FenceTracker {
    active: Option<(char, usize)>,
}

impl FenceTracker {
    /// Update fence state for `trimmed` and return its [`FenceStatus`].
    fn observe_status(&mut self, trimmed: &str) -> FenceStatus {
        if let Some((fc, min_len)) = self.active {
            if is_closing_fence_delim(trimmed, fc, min_len) {
                self.active = None;
                FenceStatus::Closed
            } else {
                FenceStatus::Inside
            }
        } else if let Some(fence) = opening_fence_delim(trimmed) {
            self.active = Some(fence);
            FenceStatus::Opened
        } else {
            FenceStatus::Outside
        }
    }

    /// Return `true` if the line is part of a fenced block (opening, interior, or closing).
    fn observe(&mut self, trimmed: &str) -> bool {
        self.observe_status(trimmed) != FenceStatus::Outside
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FilteredKind {
    Normal,
    Decorative,
}

fn finalize_line_group(group: &mut Vec<PendingLine<'_>>) -> Option<CommentBlock> {
    if group.is_empty() {
        return None;
    }
    let mut fence = FenceTracker::default();
    let mut classified: Vec<(&str, FilteredKind)> = Vec::with_capacity(group.len());
    for line in group.iter() {
        if fence.observe(line.body) {
            classified.push((line.body, FilteredKind::Normal));
        } else if is_decorative_comment_line(line.body) {
            classified.push(("", FilteredKind::Decorative));
        } else {
            classified.push((line.body, FilteredKind::Normal));
        }
    }
    let clean_text = join_paragraphs(classified.iter().map(|&(body, _)| body));
    if clean_text.trim().is_empty() {
        group.clear();
        return None;
    }

    let first_content = classified.iter().position(|&(b, _)| !b.is_empty());
    let last_content = classified.iter().rposition(|&(b, _)| !b.is_empty());
    let first = &group[0];
    let last = &group[group.len() - 1];
    let range = Range {
        start: first.block_start_pos,
        end: last.end_pos,
    };
    let start_line = first.line;
    let end_line = last.line;

    let original_lines: Vec<CommentLineMeta> = group
        .drain(..)
        .zip(classified)
        .enumerate()
        .map(|(idx, (line, (_, kind)))| {
            let role = match (first_content, last_content) {
                (Some(lo), Some(hi)) if idx >= lo && idx <= hi && kind == FilteredKind::Normal => {
                    CommentLineRole::Content
                }
                _ => CommentLineRole::DelimiterOnly,
            };
            CommentLineMeta {
                line: line.line,
                prefix: line.prefix,
                role,
            }
        })
        .collect();

    Some(CommentBlock {
        range,
        start_line,
        end_line,
        clean_text,
        original_lines,
    })
}

/// Iterate over lines split on `\r\n`, `\n`, or standalone `\r` without allocating.
pub fn split_lines_all_eols(text: &str) -> impl Iterator<Item = &str> {
    let bytes = text.as_bytes();
    let mut pos = 0_usize;
    let mut finished = false;
    std::iter::from_fn(move || {
        if finished {
            return None;
        }
        let start = pos;
        let mut i = start;
        while i < bytes.len() {
            match bytes[i] {
                b'\r' => {
                    pos = if bytes.get(i + 1) == Some(&b'\n') {
                        i + 2
                    } else {
                        i + 1
                    };
                    return Some(&text[start..i]);
                }
                b'\n' => {
                    pos = i + 1;
                    return Some(&text[start..i]);
                }
                _ => i += 1,
            }
        }
        finished = true;
        Some(&text[start..])
    })
}

fn build_block_from_raw(
    raw: &RawComment,
    text: &str,
    line_index: &LineIndex,
) -> Option<CommentBlock> {
    let CommentKind::Line { prefix } = &raw.kind else {
        return None;
    };
    let raw_text = text.get(raw.byte_range.start..raw.byte_range.end)?;
    let trimmed_raw = raw_text
        .strip_suffix("\r\n")
        .or_else(|| raw_text.strip_suffix('\n'))
        .or_else(|| raw_text.strip_suffix('\r'))
        .unwrap_or(raw_text);
    let stripped_bodies: Vec<&str> = split_lines_all_eols(trimmed_raw)
        .map(|line| {
            line.trim()
                .strip_prefix(prefix.as_str())
                .unwrap_or(line)
                .trim()
        })
        .collect();
    let clean_text = join_paragraphs(stripped_bodies.iter().copied());
    if clean_text.trim().is_empty() {
        return None;
    }
    let (_, _, start_byte) = compute_line_placement(
        text,
        line_index,
        raw.start_line,
        raw.byte_range.start,
        raw.byte_range.end,
    );
    let range = line_index.byte_range_to_range(start_byte..raw.byte_range.end);
    let mut fence = FenceTracker::default();
    let original_lines = (raw.start_line..=raw.end_line)
        .enumerate()
        .filter(|&(_, line_no)| line_index.line_byte_range(line_no).is_some())
        .map(|(offset, line_no)| {
            let body = stripped_bodies.get(offset).copied().unwrap_or("");
            let role = if fence.observe(body) {
                CommentLineRole::Content
            } else if body.is_empty() || is_decorative_comment_line(body) {
                CommentLineRole::DelimiterOnly
            } else {
                CommentLineRole::Content
            };
            CommentLineMeta {
                line: line_no,
                prefix: prefix.clone(),
                role,
            }
        })
        .collect();

    Some(CommentBlock {
        range,
        start_line: raw.start_line,
        end_line: raw.end_line,
        clean_text,
        original_lines,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockHasClose {
    Closed,
    Unclosed,
}

fn build_block_comment(
    raw: &RawComment,
    text: &str,
    line_index: &LineIndex,
) -> Option<CommentBlock> {
    let CommentKind::Block { open, close } = &raw.kind else {
        return None;
    };

    let raw_text = text.get(raw.byte_range.start..raw.byte_range.end)?;
    let (_, _, block_byte_start) = compute_line_placement(
        text,
        line_index,
        raw.start_line,
        raw.byte_range.start,
        raw.byte_range.end,
    );

    let after_open = raw_text.strip_prefix(open.as_str()).unwrap_or(raw_text);
    let (inner, has_close) = match after_open.strip_suffix(close.as_str()) {
        Some(stripped) => (stripped, BlockHasClose::Closed),
        None => (after_open, BlockHasClose::Unclosed),
    };

    let (bodies, line_prefixes, line_roles) =
        split_block_comment_lines(inner, open, close, has_close);

    let clean_text = join_paragraphs(bodies.iter().copied());
    if clean_text.trim().is_empty() {
        return None;
    }

    let original_lines = build_block_line_metas(raw, line_prefixes, &line_roles);

    Some(CommentBlock {
        range: line_index.byte_range_to_range(block_byte_start..raw.byte_range.end),
        start_line: raw.start_line,
        end_line: raw.end_line,
        clean_text,
        original_lines,
    })
}

fn supports_star_margin(open: &str) -> bool {
    matches!(open, "/*" | "/**" | "/*!")
}

fn split_block_comment_lines<'a>(
    inner: &'a str,
    open: &str,
    close: &str,
    has_close: BlockHasClose,
) -> (Vec<&'a str>, Vec<String>, Vec<CommentLineRole>) {
    let mut bodies = Vec::new();
    let mut line_prefixes = Vec::new();
    let mut line_roles = Vec::new();
    let allow_stars = supports_star_margin(open);
    let split_lines: Vec<&'a str> = split_lines_all_eols(inner).collect();
    let total = split_lines.len();

    let mut fence = FenceTracker::default();
    for (idx, piece) in split_lines.into_iter().enumerate() {
        let trimmed = piece.trim();
        if idx == 0 {
            line_prefixes.push(open.to_owned());
            let head = if allow_stars {
                let mut s = if piece.starts_with('*') {
                    let after_stars = piece.trim_start_matches('*');
                    if after_stars.is_empty() || after_stars.starts_with([' ', '\t']) {
                        after_stars
                    } else {
                        piece
                    }
                } else {
                    piece
                };
                if total == 1 && has_close == BlockHasClose::Closed {
                    s = s.trim_end_matches('*');
                }
                s.trim()
            } else {
                trimmed
            };
            if fence.observe(head) || (!head.is_empty() && !is_decorative_comment_line(head)) {
                bodies.push(head);
                line_roles.push(CommentLineRole::Content);
            } else {
                line_roles.push(CommentLineRole::DelimiterOnly);
            }
        } else if has_close == BlockHasClose::Closed
            && idx + 1 == total
            && (trimmed.is_empty() || (allow_stars && trimmed.trim_start_matches('*').is_empty()))
        {
            line_prefixes.push(close.to_owned());
            line_roles.push(CommentLineRole::DelimiterOnly);
        } else {
            let body = if allow_stars
                && let Some(after_star) = trimmed.strip_prefix('*')
                && (after_star.is_empty()
                    || after_star.starts_with([' ', '\t'])
                    || after_star.bytes().all(|b| b == b'*'))
            {
                line_prefixes.push("*".to_owned());
                after_star.trim()
            } else {
                line_prefixes.push(String::new());
                trimmed
            };
            if fence.observe(body) {
                bodies.push(body);
                line_roles.push(CommentLineRole::Content);
            } else if is_decorative_comment_line(body) {
                bodies.push("");
                line_roles.push(CommentLineRole::DelimiterOnly);
            } else {
                bodies.push(body);
                line_roles.push(CommentLineRole::Content);
            }
        }
    }

    (bodies, line_prefixes, line_roles)
}

fn build_block_line_metas(
    raw: &RawComment,
    line_prefixes: Vec<String>,
    line_roles: &[CommentLineRole],
) -> Vec<CommentLineMeta> {
    let mut prefixes_iter = line_prefixes.into_iter();
    (raw.start_line..=raw.end_line)
        .enumerate()
        .map(|(idx, line_no)| CommentLineMeta {
            line: line_no,
            prefix: prefixes_iter.next().unwrap_or_default(),
            role: line_roles
                .get(idx)
                .copied()
                .unwrap_or(CommentLineRole::Content),
        })
        .collect()
}

/// Parse a `CommonMark` §4.5 opening code fence delimiter on an already-trimmed line
/// (3+ `` ` `` or `~`; backtick fences forbid `` ` `` in the info string).
fn opening_fence_delim(trimmed: &str) -> Option<(char, usize)> {
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = trimmed.bytes().take_while(|&b| b == first).count();
    if len < 3 {
        return None;
    }
    let info = &trimmed[len..];
    if first == b'`' && info.contains('`') {
        return None;
    }
    Some((char::from(first), len))
}

/// Return `true` when an already-trimmed line closes an open `CommonMark` §4.5 code fence
/// (`>= min_len` repetitions of `fence_char` and nothing else).
fn is_closing_fence_delim(trimmed: &str, fence_char: char, min_len: usize) -> bool {
    let fence_byte = if fence_char == '`' { b'`' } else { b'~' };
    trimmed.len() >= min_len && trimmed.bytes().all(|b| b == fence_byte)
}

/// Return `true` when a non-empty comment line consists solely of decorative
/// punctuation/symbols (such as `===---===//` or `********`) with no letters or digits.
fn is_decorative_comment_line(trimmed: &str) -> bool {
    !trimmed.is_empty() && !trimmed.chars().any(char::is_alphanumeric)
}

/// Return whether `trimmed` starts a bullet (`- `, `* `, `+ `) or ordered (`1. `, `1) `) list item.
fn is_markdown_list_item(trimmed: &str) -> bool {
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return true;
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0
        && trimmed
            .get(digits..)
            .is_some_and(|after| after.starts_with(". ") || after.starts_with(") "))
}

/// Return `true` when a comment line starts a structured item (Doxygen/JSDoc `@tag`
/// or `\tag`, Markdown heading, or list item) that must stay on its own line.
fn starts_structured_comment_line(trimmed: &str) -> bool {
    if let Some(rest) = trimmed
        .strip_prefix('@')
        .or_else(|| trimmed.strip_prefix('\\'))
        && rest
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic())
    {
        return true;
    }
    if is_markdown_list_item(trimmed) {
        return true;
    }
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    hashes > 0 && hashes <= 6 && trimmed.as_bytes().get(hashes) == Some(&b' ')
}

fn ends_with_abbrev(tail: &str, abbrev: &str) -> bool {
    tail.strip_suffix(abbrev).is_some_and(|before| {
        before
            .chars()
            .next_back()
            .is_none_or(|ch| !ch.is_alphabetic())
    })
}

/// Return `true` when `text` ends with sentence/clause-terminating punctuation
/// (excluding common Latin abbreviations like `e.g.`, `i.e.`, `etc.`, `vs.`),
/// indicating an intentional hard line break rather than an 80-column soft wrap.
fn ends_with_hard_line_break(text: &str) -> bool {
    let tail = text
        .trim_end()
        .trim_end_matches(['"', '\'', ')', ']', '”', '’', '）', '》', '」']);
    if ["e.g.", "i.e.", "etc.", "vs.", "E.g.", "I.e."]
        .iter()
        .any(|abbrev| ends_with_abbrev(tail, abbrev))
    {
        return false;
    }
    tail.chars().next_back().is_some_and(|ch| {
        matches!(
            ch,
            '.' | '!' | '?' | ':' | ';' | '。' | '！' | '？' | '：' | '；'
        )
    })
}

/// Join comment line bodies into paragraphs, collapsing ordinary wrapped prose into
/// single spaces while preserving blank lines as `"\n\n"` and keeping structured
/// lines (`@param`, `@throws`, list items, headings) and sentence-ending hard breaks
/// on separate `"\n"` lines.
fn join_paragraphs<'a>(lines: impl IntoIterator<Item = &'a str>) -> String {
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut fence = FenceTracker::default();
    let mut just_closed_fence = false;

    for line in lines {
        let trimmed = line.trim();
        match fence.observe_status(trimmed) {
            status @ (FenceStatus::Opened | FenceStatus::Inside | FenceStatus::Closed) => {
                just_closed_fence = status == FenceStatus::Closed;
                if !current.is_empty() {
                    current.push('\n');
                }
                current.push_str(trimmed);
                continue;
            }
            FenceStatus::Outside => {}
        }
        if trimmed.is_empty() || is_decorative_comment_line(trimmed) {
            if !current.is_empty() {
                paragraphs.push(std::mem::take(&mut current));
            }
            just_closed_fence = false;
        } else if current.is_empty() {
            current.push_str(trimmed);
            just_closed_fence = false;
        } else if just_closed_fence
            || starts_structured_comment_line(trimmed)
            || ends_with_hard_line_break(&current)
        {
            current.push('\n');
            current.push_str(trimmed);
            just_closed_fence = false;
        } else {
            current.push(' ');
            current.push_str(trimmed);
            just_closed_fence = false;
        }
    }
    if !current.is_empty() {
        paragraphs.push(current);
    }

    paragraphs.join("\n\n")
}

/// Classify a raw line-comment prefix (longest matching marker wins).
///
/// Runs of 4+ slashes (`////`) are classified as plain `"//"` banner comments
/// rather than `"///"` doc comments.
pub(crate) fn line_comment_prefix(raw: &str) -> String {
    if raw.starts_with("////") {
        return "//".to_owned();
    }
    for candidate in ["///", "//!", "//", "##", "#", "--", ";;", ";", "%%", "%"] {
        if raw.starts_with(candidate) {
            return candidate.to_owned();
        }
    }
    "//".to_owned()
}

/// Match a Lua/CMake long-bracket opening delimiter (`[[`, `[=[`, ...) at the start of `s`,
/// returning `(open_len, eq_count)`.
pub(crate) fn match_long_bracket_open(s: &str) -> Option<(usize, usize)> {
    let rest = s.strip_prefix('[')?;
    let eq_count = rest.bytes().take_while(|&b| b == b'=').count();
    rest.as_bytes()
        .get(eq_count)
        .filter(|&&b| b == b'[')
        .map(|_| (1 + eq_count + 1, eq_count))
}

pub(crate) fn format_long_bracket_close(eq_count: usize) -> String {
    let mut close = String::with_capacity(eq_count + 2);
    close.push(']');
    for _ in 0..eq_count {
        close.push('=');
    }
    close.push(']');
    close
}

/// Classify a raw block-comment opening and closing delimiter pair.
pub(crate) fn block_comment_delimiters(raw: &str) -> (String, String) {
    for prefix in ["--", "#"] {
        if let Some(rest) = raw.strip_prefix(prefix)
            && let Some((open_len, eq_count)) = match_long_bracket_open(rest)
        {
            let open = raw[..prefix.len() + open_len].to_owned();
            return (open, format_long_bracket_close(eq_count));
        }
    }
    if raw.starts_with("/***") {
        return ("/*".to_owned(), "*/".to_owned());
    }
    for (open, close) in [
        ("/**", "*/"),
        ("/*!", "*/"),
        ("/*", "*/"),
        ("<!--", "-->"),
        ("{-", "-}"),
        ("#|", "|#"),
        ("<#", "#>"),
        ("(*", "*)"),
    ] {
        // Avoid matching empty `/**/` as `open = "/**"` (it is `/*` + `*/`).
        if raw.starts_with(open) && !(open == "/**" && raw.starts_with("/**/")) {
            return (open.to_owned(), close.to_owned());
        }
    }
    ("/*".to_owned(), "*/".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_line(text: &str, line_index: &LineIndex, line: u32, start_col: usize) -> RawComment {
        let lb = line_index.line_byte_range(line).unwrap();
        let start = lb.start + start_col;
        let line_str = &text[start..lb.end];
        let prefix = line_comment_prefix(line_str);
        RawComment {
            byte_range: start..lb.end,
            start_line: line,
            end_line: line,
            kind: CommentKind::Line { prefix },
        }
    }

    #[test]
    fn merges_adjacent_line_comments_with_blank_paragraph_break() {
        let src =
            "    // First sentence\n    // continues here.\n    //\n    // Second paragraph.\n";
        let idx = LineIndex::new(src);
        let raw = vec![
            raw_line(src, &idx, 0, 4),
            raw_line(src, &idx, 1, 4),
            raw_line(src, &idx, 2, 4),
            raw_line(src, &idx, 3, 4),
        ];

        let blocks = merge_comments(raw, src, &idx);
        assert_eq!(blocks.len(), 1, "should merge into one block");
        let block = &blocks[0];
        assert_eq!(block.original_lines.len(), 4, "4 original lines preserved");
        assert_eq!(
            block.clean_text, "First sentence continues here.\n\nSecond paragraph.",
            "paragraph break preserved"
        );
        assert_eq!(
            block.range.start.character, 0,
            "full-line block starts at col 0"
        );
    }

    #[test]
    fn splits_different_prefixes_and_indents() {
        let src = "/// Doc line 1\n/// Doc line 2\n// Normal comment\n  // Indented comment\n";
        let idx = LineIndex::new(src);
        let raw = vec![
            raw_line(src, &idx, 0, 0),
            raw_line(src, &idx, 1, 0),
            raw_line(src, &idx, 2, 0),
            raw_line(src, &idx, 3, 2),
        ];

        let blocks = merge_comments(raw, src, &idx);
        assert_eq!(blocks.len(), 3, "should split into 3 distinct blocks");
        assert_eq!(
            blocks[0].original_lines[0].prefix, "///",
            "doc comment prefix kept"
        );
    }

    #[test]
    fn does_not_merge_trailing_inline_comments() {
        let src = "let a = 1; // alpha\nlet b = 2; // beta\n";
        let idx = LineIndex::new(src);
        let raw = vec![raw_line(src, &idx, 0, 11), raw_line(src, &idx, 1, 11)];

        let blocks = merge_comments(raw, src, &idx);
        assert_eq!(blocks.len(), 2, "trailing inline comments stay separate");
        let start = idx.position_to_offset(blocks[0].range.start);
        let end = idx.position_to_offset(blocks[0].range.end);
        assert_eq!(
            &src[start..end],
            "// alpha",
            "trailing comment range excludes code"
        );
    }

    #[test]
    fn formats_single_and_multi_line_block_comments() {
        let single_src = "  /* Hello world */";
        let single_idx = LineIndex::new(single_src);
        let single_raw = vec![RawComment {
            byte_range: 2..single_src.len(),
            start_line: 0,
            end_line: 0,
            kind: CommentKind::Block {
                open: "/*".to_owned(),
                close: "*/".to_owned(),
            },
        }];
        let single_blocks = merge_comments(single_raw, single_src, &single_idx);
        assert_eq!(
            single_blocks[0].clean_text, "Hello world",
            "single-line block comment text extracted"
        );

        let multi_src = "  /**\n   * First line\n   * second line\n   */";
        let multi_idx = LineIndex::new(multi_src);
        let multi_raw = vec![RawComment {
            byte_range: 2..multi_src.len(),
            start_line: 0,
            end_line: 3,
            kind: CommentKind::Block {
                open: "/**".to_owned(),
                close: "*/".to_owned(),
            },
        }];
        let multi_blocks = merge_comments(multi_raw, multi_src, &multi_idx);
        assert_eq!(
            multi_blocks[0].clean_text, "First line second line",
            "jsdoc star margins stripped"
        );
    }

    #[test]
    fn empty_and_unterminated_block_comments_and_indent_preservation() {
        // Empty `/**/` must classify as `/*`..`*/` and produce zero blocks.
        assert_eq!(
            block_comment_delimiters("/**/"),
            ("/*".to_owned(), "*/".to_owned()),
            "empty /**/ must not match 3-char /** opener"
        );
        let empty_idx = LineIndex::new("/**/");
        let empty_raw = vec![RawComment {
            byte_range: 0..4,
            start_line: 0,
            end_line: 0,
            kind: CommentKind::Block {
                open: "/*".to_owned(),
                close: "*/".to_owned(),
            },
        }];
        assert_eq!(
            merge_comments(empty_raw, "/**/", &empty_idx),
            Vec::<CommentBlock>::new(),
            "empty /**/ must be skipped"
        );

        // Unterminated `/* foo` must strip leading `/*`.
        let unterm_src = "/* hello world";
        let unterm_idx = LineIndex::new(unterm_src);
        let unterm_raw = vec![RawComment {
            byte_range: 0..unterm_src.len(),
            start_line: 0,
            end_line: 0,
            kind: CommentKind::Block {
                open: "/*".to_owned(),
                close: "*/".to_owned(),
            },
        }];
        let unterm_blocks = merge_comments(unterm_raw, unterm_src, &unterm_idx);
        assert_eq!(
            unterm_blocks[0].clean_text, "hello world",
            "unterminated block comment must strip opening delimiter"
        );

        // Indented full-line comment: block.range starts at col 0.
        let src = "    // first line\n    // second line\n";
        let idx = LineIndex::new(src);
        let raws = vec![raw_line(src, &idx, 0, 4), raw_line(src, &idx, 1, 4)];
        let merged =
            merge_comments_with_options(raws.clone(), src, &idx, MergeLineComments::Enabled);
        assert_eq!(merged.len(), 1, "merged mode groups adjacent lines");
        assert_eq!(
            merged[0].range.start.character, 0,
            "block.range starts at col 0 for full-line comments"
        );
        let unmerged = merge_comments_with_options(raws, src, &idx, MergeLineComments::Disabled);
        assert_eq!(
            unmerged.len(),
            2,
            "disabled merge keeps adjacent lines separate"
        );
    }

    #[test]
    fn preserves_crlf_sanitizes_close_delimiter_and_non_c_block_stars() {
        // HTML comment bullets must not get Javadoc star margins.
        let html = "<!--\n* bullet\n-->";
        let html_idx = LineIndex::new(html);
        let html_raw = vec![RawComment {
            byte_range: 0..html.len(),
            start_line: 0,
            end_line: 2,
            kind: CommentKind::Block {
                open: "<!--".to_owned(),
                close: "-->".to_owned(),
            },
        }];
        let html_blocks = merge_comments(html_raw, html, &html_idx);
        assert_eq!(
            html_blocks[0].clean_text, "* bullet",
            "HTML bullet asterisk kept"
        );

        // Indented multiline raw line comment starts at col 0 for full-line placement.
        let ml_src = "    // first\n    // second";
        let ml_idx = LineIndex::new(ml_src);
        let ml_raw = vec![RawComment {
            byte_range: 4..ml_src.len(),
            start_line: 0,
            end_line: 1,
            kind: CommentKind::Line {
                prefix: "//".to_owned(),
            },
        }];
        let ml_blocks = merge_comments(ml_raw, ml_src, &ml_idx);
        assert_eq!(
            ml_blocks[0].clean_text, "first second",
            "multiline raw line comment joins lines"
        );

        // Banner //// classified as plain //.
        assert_eq!(
            line_comment_prefix("//// heading"),
            "//",
            "4+ slashes treated as plain line comment"
        );
    }

    #[test]
    fn preserves_doxygen_tag_line_breaks_and_skips_decorative_dividers() {
        let dox = "/**\n * Constructor for the count-min sketch.\n *\n * @param width The width of the sketch matrix.\n * @param depth The depth of the sketch matrix.\n * @throws std::invalid_argument if width or depth are zero.\n */";
        let dox_idx = LineIndex::new(dox);
        let dox_raw = vec![RawComment {
            byte_range: 0..dox.len(),
            start_line: 0,
            end_line: 6,
            kind: CommentKind::Block {
                open: "/**".to_owned(),
                close: "*/".to_owned(),
            },
        }];
        let dox_blocks = merge_comments(dox_raw, dox, &dox_idx);
        assert_eq!(
            dox_blocks[0].clean_text,
            "Constructor for the count-min sketch.\n\n@param width The width of the sketch matrix.\n@param depth The depth of the sketch matrix.\n@throws std::invalid_argument if width or depth are zero.",
            "Doxygen tags stay on distinct lines"
        );

        let banner = "//===------===//\n//\n// BusTub\n//\n//===------===//\n";
        let banner_idx = LineIndex::new(banner);
        let banner_raw = vec![
            raw_line(banner, &banner_idx, 0, 0),
            raw_line(banner, &banner_idx, 1, 0),
            raw_line(banner, &banner_idx, 2, 0),
            raw_line(banner, &banner_idx, 3, 0),
            raw_line(banner, &banner_idx, 4, 0),
        ];
        let banner_blocks = merge_comments(banner_raw, banner, &banner_idx);
        assert_eq!(
            banner_blocks.len(),
            1,
            "banner header merges into one block"
        );
        assert_eq!(
            banner_blocks[0].clean_text, "BusTub",
            "decorative divider lines excluded from translatable text"
        );
        assert_eq!(
            banner_blocks[0].original_lines[0].role,
            CommentLineRole::DelimiterOnly,
            "top divider marked DelimiterOnly"
        );
        assert_eq!(
            banner_blocks[0].original_lines[1].role,
            CommentLineRole::DelimiterOnly,
            "leading blank line marked DelimiterOnly"
        );
        assert_eq!(
            banner_blocks[0].original_lines[2].role,
            CommentLineRole::Content,
            "actual title line marked Content"
        );
        assert_eq!(
            banner_blocks[0].original_lines[4].role,
            CommentLineRole::DelimiterOnly,
            "bottom divider marked DelimiterOnly"
        );
    }

    #[test]
    fn build_block_from_raw_marks_delimiter_and_content_lines() {
        let src = "// line 1 \\\n    // ---\n    // line 2\n";
        let idx = LineIndex::new(src);
        let raw = vec![RawComment {
            byte_range: 0..src.len() - 1,
            start_line: 0,
            end_line: 2,
            kind: CommentKind::Line {
                prefix: "//".to_owned(),
            },
        }];
        let blocks = merge_comments(raw, src, &idx);
        assert_eq!(blocks.len(), 1, "single merged multiline line comment");
        assert_eq!(
            blocks[0].original_lines[1].role,
            CommentLineRole::DelimiterOnly,
            "decorative divider marked DelimiterOnly"
        );
        assert_eq!(
            blocks[0].original_lines[2].role,
            CommentLineRole::Content,
            "content line marked Content"
        );
    }

    #[test]
    fn block_comment_preserves_trailing_ptr_star_markdown_bold_and_triple_star_opener() {
        for (src, expected) in [
            ("/* Returns char* */", "Returns char*"),
            ("/* **Bold** */", "**Bold**"),
            ("/*** hello ***/", "hello"),
            (
                "/*\n**Note:** important\n*ptr = 1;\n*/",
                "**Note:** important *ptr = 1;",
            ),
        ] {
            let (open, close) = block_comment_delimiters(src);
            let idx = LineIndex::new(src);
            let end_line = idx.offset_to_position(src.len()).line;
            let raw = vec![RawComment {
                byte_range: 0..src.len(),
                start_line: 0,
                end_line,
                kind: CommentKind::Block { open, close },
            }];
            let blocks = merge_comments(raw, src, &idx);
            assert_eq!(blocks.len(), 1, "expected 1 block for {src:?}");
            assert_eq!(
                blocks[0].clean_text, expected,
                "unexpected clean_text for {src:?}"
            );
        }
    }

    #[test]
    fn block_comment_roles_handle_decorative_first_line_and_double_star_close() {
        let dec = "/* ===---===\n * Real content\n */";
        let dec_idx = LineIndex::new(dec);
        let dec_raw = vec![RawComment {
            byte_range: 0..dec.len(),
            start_line: 0,
            end_line: 2,
            kind: CommentKind::Block {
                open: "/*".to_owned(),
                close: "*/".to_owned(),
            },
        }];
        let dec_blocks = merge_comments(dec_raw, dec, &dec_idx);
        assert_eq!(
            dec_blocks[0].original_lines[0].role,
            CommentLineRole::DelimiterOnly,
            "decorative divider on line 0 must be DelimiterOnly"
        );
        assert_eq!(
            dec_blocks[0].original_lines[1].role,
            CommentLineRole::Content,
            "prose line marked Content"
        );

        let dstar = "/**\n * foo\n **/";
        let dstar_idx = LineIndex::new(dstar);
        let dstar_raw = vec![RawComment {
            byte_range: 0..dstar.len(),
            start_line: 0,
            end_line: 2,
            kind: CommentKind::Block {
                open: "/**".to_owned(),
                close: "*/".to_owned(),
            },
        }];
        let dstar_blocks = merge_comments(dstar_raw, dstar, &dstar_idx);
        assert_eq!(dstar_blocks[0].clean_text, "foo", "clean text is foo");
        assert_eq!(
            dstar_blocks[0].original_lines[0].role,
            CommentLineRole::DelimiterOnly,
            "opening /** is DelimiterOnly"
        );
        assert_eq!(
            dstar_blocks[0].original_lines[1].role,
            CommentLineRole::Content,
            "middle line is Content"
        );
        assert_eq!(
            dstar_blocks[0].original_lines[2].role,
            CommentLineRole::DelimiterOnly,
            "closing **/ is DelimiterOnly"
        );

        let single = "/* text **/";
        let s_idx = LineIndex::new(single);
        let s_raw = vec![RawComment {
            byte_range: 0..single.len(),
            start_line: 0,
            end_line: 0,
            kind: CommentKind::Block {
                open: "/*".to_owned(),
                close: "*/".to_owned(),
            },
        }];
        let s_blocks = merge_comments(s_raw, single, &s_idx);
        assert_eq!(
            s_blocks[0].clean_text, "text",
            "trailing * trimmed on single-line /* text **/"
        );

        let bom_src = "\u{FEFF}  // hello bom";
        let bom_idx = LineIndex::new(bom_src);
        let bom_raw = vec![RawComment {
            byte_range: 5..bom_src.len(),
            start_line: 0,
            end_line: 0,
            kind: CommentKind::Line {
                prefix: "//".to_owned(),
            },
        }];
        let bom_blocks = merge_comments(bom_raw, bom_src, &bom_idx);
        assert_eq!(
            bom_blocks[0].range.start.character, 1,
            "block range starts immediately after leading BOM on line 0"
        );
    }

    #[test]
    fn line_comments_preserve_fenced_code_blocks_and_symbol_only_lines() {
        let src = "\
/// Example usage:
/// ```rust
/// fn main() {
///
/// {
/// }
/// }
/// ```
/// After fence prose.
fn main() {}
";
        let idx = LineIndex::new(src);
        let raws: Vec<RawComment> = src
            .lines()
            .enumerate()
            .take(9)
            .map(|(line_no, line)| {
                let start = idx
                    .line_byte_range(u32::try_from(line_no).expect("line"))
                    .expect("range")
                    .start;
                RawComment {
                    byte_range: start..start + line.len(),
                    start_line: u32::try_from(line_no).expect("line"),
                    end_line: u32::try_from(line_no).expect("line"),
                    kind: CommentKind::Line {
                        prefix: "///".to_owned(),
                    },
                }
            })
            .collect();

        let blocks = merge_comments(raws, src, &idx);
        assert_eq!(blocks.len(), 1, "expected single merged doc block");
        assert_eq!(
            blocks[0].clean_text,
            "Example usage:\n```rust\nfn main() {\n\n{\n}\n}\n```\nAfter fence prose.",
            "fenced code delimiters, blank lines, and symbol-only lines must remain intact"
        );
        assert!(
            blocks[0]
                .original_lines
                .iter()
                .all(|m| m.role == CommentLineRole::Content),
            "every line including fence delimiters and symbol-only code lines must stay Content"
        );
    }

    #[test]
    fn build_block_from_raw_and_block_comment_preserve_fenced_code_blocks() {
        let raw_src = "/// ```\n/// {\n/// }\n/// ```\n";
        let raw_idx = LineIndex::new(raw_src);
        let raw = RawComment {
            byte_range: 0..raw_src.trim_end_matches('\n').len(),
            start_line: 0,
            end_line: 3,
            kind: CommentKind::Line {
                prefix: "///".to_owned(),
            },
        };
        let raw_block = build_block_from_raw(&raw, raw_src, &raw_idx).expect("raw block");
        assert_eq!(raw_block.clean_text, "```\n{\n}\n```");
        assert!(
            raw_block
                .original_lines
                .iter()
                .all(|m| m.role == CommentLineRole::Content),
            "raw line block with fence must mark fence and symbol-only lines as Content"
        );

        let block_src = "/**\n * Intro:\n * ```rust\n * {\n * \n * }\n * ```\n * Outro.\n */\n";
        let block_idx = LineIndex::new(block_src);
        let block_end = block_src.trim_end_matches('\n').len();
        let block_raw = RawComment {
            byte_range: 0..block_end,
            start_line: 0,
            end_line: 8,
            kind: CommentKind::Block {
                open: "/**".to_owned(),
                close: "*/".to_owned(),
            },
        };
        let blocks = merge_comments(vec![block_raw], block_src, &block_idx);
        assert_eq!(blocks.len(), 1);
        assert_eq!(
            blocks[0].clean_text, "Intro:\n```rust\n{\n\n}\n```\nOutro.",
            "block comment fenced code must preserve delimiters, blank lines, and symbols"
        );
        assert_eq!(
            blocks[0]
                .original_lines
                .last()
                .expect("closing line meta")
                .role,
            CommentLineRole::DelimiterOnly,
            "closing */ line must remain DelimiterOnly"
        );
        assert!(
            blocks[0].original_lines[1..8]
                .iter()
                .all(|m| m.role == CommentLineRole::Content),
            "middle fenced lines and prose must remain Content"
        );
    }

    #[test]
    fn split_block_comment_lines_handles_standalone_cr_line_endings() {
        let src = "/*\r * First line\r * Second line\r */\rfn f() {}\r";
        let idx = LineIndex::new(src);
        let comment_end = src.find("*/").expect("close") + 2;
        let raw = RawComment {
            byte_range: 0..comment_end,
            start_line: 0,
            end_line: 3,
            kind: CommentKind::Block {
                open: "/*".to_owned(),
                close: "*/".to_owned(),
            },
        };
        let blocks = merge_comments(vec![raw], src, &idx);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].clean_text, "First line Second line");
        assert_eq!(blocks[0].original_lines.len(), 4);
        assert_eq!(
            blocks[0].original_lines[0].role,
            CommentLineRole::DelimiterOnly
        );
        assert_eq!(blocks[0].original_lines[1].role, CommentLineRole::Content);
        assert_eq!(blocks[0].original_lines[2].role, CommentLineRole::Content);
        assert_eq!(
            blocks[0].original_lines[3].role,
            CommentLineRole::DelimiterOnly
        );
    }

    #[test]
    fn unclosed_block_comment_multiline_banner_and_abbrev_boundary() {
        let unclosed = "/**\n * hello\n *";
        let u_idx = LineIndex::new(unclosed);
        let u_raw = RawComment {
            byte_range: 0..unclosed.len(),
            start_line: 0,
            end_line: 2,
            kind: CommentKind::Block {
                open: "/**".to_owned(),
                close: "*/".to_owned(),
            },
        };
        let u_blocks = merge_comments(vec![u_raw], unclosed, &u_idx);
        assert_eq!(u_blocks.len(), 1);
        assert_ne!(
            u_blocks[0].original_lines[2].prefix, "*/",
            "unclosed block comment must not stamp synthetic closing delimiter"
        );

        let banner = "/*** Title\n * Body\n */";
        let b_idx = LineIndex::new(banner);
        let b_raw = RawComment {
            byte_range: 0..banner.len(),
            start_line: 0,
            end_line: 2,
            kind: CommentKind::Block {
                open: "/*".to_owned(),
                close: "*/".to_owned(),
            },
        };
        let b_blocks = merge_comments(vec![b_raw], banner, &b_idx);
        assert_eq!(b_blocks[0].clean_text, "Title Body");

        let bold = "/* **Bold**\n * Body\n */";
        let bold_idx = LineIndex::new(bold);
        let bold_raw = vec![RawComment {
            byte_range: 0..bold.len(),
            start_line: 0,
            end_line: 2,
            kind: CommentKind::Block {
                open: "/*".to_owned(),
                close: "*/".to_owned(),
            },
        }];
        let bold_blocks = merge_comments(bold_raw, bold, &bold_idx);
        assert_eq!(bold_blocks[0].clean_text, "**Bold** Body");

        let devs = "// Notify the devs.\n// Next line.\n";
        let d_idx = LineIndex::new(devs);
        let d_raws = vec![
            RawComment {
                byte_range: 0..19,
                start_line: 0,
                end_line: 0,
                kind: CommentKind::Line {
                    prefix: "//".to_owned(),
                },
            },
            RawComment {
                byte_range: 20..33,
                start_line: 1,
                end_line: 1,
                kind: CommentKind::Line {
                    prefix: "//".to_owned(),
                },
            },
        ];
        let d_blocks = merge_comments(d_raws, devs, &d_idx);
        assert_eq!(
            d_blocks[0].clean_text, "Notify the devs.\nNext line.",
            "words ending in vs. must not suppress hard line break"
        );
    }

    #[test]
    fn split_lines_all_eols_and_block_comment_fence_paragraphs() {
        fn collect(s: &str) -> Vec<&str> {
            crate::split_lines_all_eols(s).collect()
        }
        assert_eq!(collect(""), vec![""]);
        assert_eq!(collect("a"), vec!["a"]);
        assert_eq!(collect("a\n"), vec!["a", ""]);
        assert_eq!(collect("a\r\nb\rc\n\n"), vec!["a", "b", "c", "", ""]);
        assert_eq!(collect("\r\n"), vec!["", ""]);
        assert_eq!(collect("\r"), vec!["", ""]);

        let closed = concat!(
            "/**\n",
            " * Intro line\n",
            " * wrapped here.\n",
            " * ```rust\n",
            " * let a = 1;\n",
            " *\n",
            " * let b = 2;\n",
            " * ```\n",
            " * Outro line.\n",
            " */"
        );
        let c_idx = LineIndex::new(closed);
        let c_raw = RawComment {
            byte_range: 0..closed.len(),
            start_line: 0,
            end_line: c_idx.offset_to_position(closed.len()).line,
            kind: CommentKind::Block {
                open: "/**".to_owned(),
                close: "*/".to_owned(),
            },
        };
        let c_blocks = merge_comments(vec![c_raw], closed, &c_idx);
        assert_eq!(
            c_blocks[0].clean_text,
            "Intro line wrapped here.\n```rust\nlet a = 1;\n\nlet b = 2;\n```\nOutro line.",
            "soft-wrapped prose before fence joins while fence and inner blank stay intact"
        );

        let unclosed_fence = "/**\n * ```rust\n * let x = 1;\n *\n * let y = 2;\n */";
        let u_idx = LineIndex::new(unclosed_fence);
        let u_raw = RawComment {
            byte_range: 0..unclosed_fence.len(),
            start_line: 0,
            end_line: u_idx.offset_to_position(unclosed_fence.len()).line,
            kind: CommentKind::Block {
                open: "/**".to_owned(),
                close: "*/".to_owned(),
            },
        };
        let u_blocks = merge_comments(vec![u_raw], unclosed_fence, &u_idx);
        assert_eq!(
            u_blocks[0].clean_text, "```rust\nlet x = 1;\n\nlet y = 2;",
            "unclosed fence inside block comment preserves lines up to closing delimiter"
        );
        assert_eq!(
            u_blocks[0]
                .original_lines
                .last()
                .expect("closing line")
                .role,
            CommentLineRole::DelimiterOnly,
            "closing */ must stay DelimiterOnly even when fence is unclosed"
        );
    }

    #[test]
    fn block_delimiters_handle_overlapping_unclosed_cmake_brackets_and_unclosed_banner() {
        for (raw, expected_open, expected_close) in [
            ("<!-->", "<!--", "-->"),
            ("<!--->", "<!--", "-->"),
            ("{-}", "{-", "-}"),
            ("#|#", "#|", "|#"),
            ("<#>", "<#", "#>"),
            ("(*)", "(*", "*)"),
            ("#[[ note ]]", "#[[", "]]"),
            ("#[=[ note ]=]", "#[=[", "]=]"),
        ] {
            assert_eq!(
                block_comment_delimiters(raw),
                (expected_open.to_owned(), expected_close.to_owned()),
                "unexpected delimiters for {raw:?}"
            );
        }

        for degenerate in ["<!-->", "<!--->", "{-}", "#|#", "<#>", "(*)"] {
            let (open, close) = block_comment_delimiters(degenerate);
            let idx = LineIndex::new(degenerate);
            let raw = RawComment {
                byte_range: 0..degenerate.len(),
                start_line: 0,
                end_line: 0,
                kind: CommentKind::Block { open, close },
            };
            assert_eq!(
                merge_comments(vec![raw], degenerate, &idx),
                Vec::<CommentBlock>::new(),
                "degenerate overlapping delimiter {degenerate:?} must produce no block"
            );
        }

        let single_unclosed = "/*** Title";
        let (open, close) = block_comment_delimiters(single_unclosed);
        let idx = LineIndex::new(single_unclosed);
        let blocks = merge_comments(
            vec![RawComment {
                byte_range: 0..single_unclosed.len(),
                start_line: 0,
                end_line: 0,
                kind: CommentKind::Block { open, close },
            }],
            single_unclosed,
            &idx,
        );
        assert_eq!(
            blocks[0].clean_text, "Title",
            "unclosed single-line /*** Title must strip leading * banner uniformly"
        );

        let ptr_unclosed = "/* Returns char*";
        let ptr_idx = LineIndex::new(ptr_unclosed);
        let ptr_blocks = merge_comments(
            vec![RawComment {
                byte_range: 0..ptr_unclosed.len(),
                start_line: 0,
                end_line: 0,
                kind: CommentKind::Block {
                    open: "/*".to_owned(),
                    close: "*/".to_owned(),
                },
            }],
            ptr_unclosed,
            &ptr_idx,
        );
        assert_eq!(
            ptr_blocks[0].clean_text, "Returns char*",
            "unclosed single-line block comment must preserve trailing *"
        );
    }

    #[test]
    fn blank_star_separator_in_jsdoc_stays_content_and_non_c_blocks_preserve_stars() {
        // Deliberate behavior: blank `*` lines inside `/** ... */` remain Content for paragraph alignment.
        let jsdoc = "/**\n * Para one.\n *\n * Para two.\n */";
        let idx = LineIndex::new(jsdoc);
        let raw = RawComment {
            byte_range: 0..jsdoc.len(),
            start_line: 0,
            end_line: 4,
            kind: CommentKind::Block {
                open: "/**".to_owned(),
                close: "*/".to_owned(),
            },
        };
        let blocks = merge_comments(vec![raw], jsdoc, &idx);
        assert_eq!(blocks.len(), 1, "single jsdoc block");
        assert_eq!(blocks[0].clean_text, "Para one.\n\nPara two.");
        let expected_roles = [
            (0, "/**", CommentLineRole::DelimiterOnly),
            (1, "*", CommentLineRole::Content),
            (2, "*", CommentLineRole::Content),
            (3, "*", CommentLineRole::Content),
            (4, "*/", CommentLineRole::DelimiterOnly),
        ];
        assert_eq!(blocks[0].original_lines.len(), expected_roles.len());
        for (meta, (line, prefix, role)) in blocks[0].original_lines.iter().zip(expected_roles) {
            assert_eq!(meta.line, line, "line index mismatch");
            assert_eq!(meta.prefix, prefix, "prefix mismatch on line {line}");
            assert_eq!(meta.role, role, "role mismatch on line {line}");
        }

        // Non-C block styles do not strip `*` bullet margins.
        let non_c_samples = [
            ("{-\n* item one\n-}", "{-", "-}"),
            ("#|\n* item one\n|#", "#|", "|#"),
            ("<#\n* item one\n#>", "<#", "#>"),
            ("(*\n* item one\n*)", "(*", "*)"),
            ("--[[\n* item one\n]]", "--[[", "]]"),
            ("--[==[\n* item one\n]==]", "--[==[", "]==]"),
            ("#[[\n* item one\n]]", "#[[", "]]"),
        ];
        for (src, open, close) in non_c_samples {
            let s_idx = LineIndex::new(src);
            let s_raw = RawComment {
                byte_range: 0..src.len(),
                start_line: 0,
                end_line: 2,
                kind: CommentKind::Block {
                    open: open.to_owned(),
                    close: close.to_owned(),
                },
            };
            let out = merge_comments(vec![s_raw], src, &s_idx);
            assert_eq!(out.len(), 1, "block emitted for {open}..{close}");
            assert_eq!(
                out[0].clean_text, "* item one",
                "{open}..{close} preserves leading * bullet"
            );
            assert_eq!(
                out[0].original_lines[0].role,
                CommentLineRole::DelimiterOnly
            );
            assert_eq!(out[0].original_lines[1].role, CommentLineRole::Content);
            assert_eq!(
                out[0].original_lines[2].role,
                CommentLineRole::DelimiterOnly
            );
        }
    }

    #[test]
    fn merge_splits_on_gaps_indents_prefixes_and_mixed_adjacency() {
        assert_eq!(
            MergeLineComments::default(),
            MergeLineComments::Enabled,
            "default merge mode is Enabled"
        );

        // Blank code line gap splits adjacent full-line comments even when Enabled.
        let gap_src = "// group one\n\n// group two\n";
        let gap_idx = LineIndex::new(gap_src);
        let gap_blocks = merge_comments(
            vec![
                raw_line(gap_src, &gap_idx, 0, 0),
                raw_line(gap_src, &gap_idx, 2, 0),
            ],
            gap_src,
            &gap_idx,
        );
        assert_eq!(gap_blocks.len(), 2, "blank code line breaks merge");

        // Tab vs spaces indent mismatch splits.
        let indent_src = "\t// tabbed\n    // spaced\n";
        let indent_idx = LineIndex::new(indent_src);
        let indent_blocks = merge_comments(
            vec![
                raw_line(indent_src, &indent_idx, 0, 1),
                raw_line(indent_src, &indent_idx, 1, 4),
            ],
            indent_src,
            &indent_idx,
        );
        assert_eq!(indent_blocks.len(), 2, "tab vs spaces indent splits");

        // Full-line + trailing inline + block + full-line never merge across kinds/placements.
        let mixed_src = "// full one\nlet x = 1; // inline\n/* block */\n// full two\n";
        let mixed_idx = LineIndex::new(mixed_src);
        let block_start = mixed_src.find("/*").expect("block start");
        let block_end = mixed_src.find("*/").expect("block end") + 2;
        let mixed_blocks = merge_comments(
            vec![
                raw_line(mixed_src, &mixed_idx, 0, 0),
                raw_line(mixed_src, &mixed_idx, 1, 11),
                RawComment {
                    byte_range: block_start..block_end,
                    start_line: 2,
                    end_line: 2,
                    kind: CommentKind::Block {
                        open: "/*".to_owned(),
                        close: "*/".to_owned(),
                    },
                },
                raw_line(mixed_src, &mixed_idx, 3, 0),
            ],
            mixed_src,
            &mixed_idx,
        );
        let mixed_texts: Vec<&str> = mixed_blocks.iter().map(|b| b.clean_text.as_str()).collect();
        assert_eq!(
            mixed_texts,
            vec!["full one", "inline", "block", "full two"],
            "mixed full-line, inline, and block stay distinct"
        );
    }

    #[test]
    fn empty_groups_leading_trailing_blanks_and_block_ranges() {
        // Whitespace-only and decorative-only line groups emit zero blocks.
        let empty_src = "//   \n// ---===\n//\n";
        let empty_idx = LineIndex::new(empty_src);
        let empty_blocks = merge_comments(
            vec![
                raw_line(empty_src, &empty_idx, 0, 0),
                raw_line(empty_src, &empty_idx, 1, 0),
                raw_line(empty_src, &empty_idx, 2, 0),
            ],
            empty_src,
            &empty_idx,
        );
        assert_eq!(
            empty_blocks,
            Vec::<CommentBlock>::new(),
            "pure blank/decorative group produces no block"
        );

        // Leading/trailing blanks are DelimiterOnly while interior blank paragraph break is Content.
        let pad_src = "//\n// Para one\n//\n// Para two\n//\n";
        let pad_idx = LineIndex::new(pad_src);
        let pad_raws: Vec<RawComment> = (0..5_u32)
            .map(|line| raw_line(pad_src, &pad_idx, line, 0))
            .collect();
        let pad_blocks = merge_comments(pad_raws, pad_src, &pad_idx);
        assert_eq!(pad_blocks.len(), 1);
        assert_eq!(pad_blocks[0].clean_text, "Para one\n\nPara two");
        let roles: Vec<CommentLineRole> = pad_blocks[0]
            .original_lines
            .iter()
            .map(|m| m.role)
            .collect();
        assert_eq!(
            roles,
            vec![
                CommentLineRole::DelimiterOnly,
                CommentLineRole::Content,
                CommentLineRole::Content,
                CommentLineRole::Content,
                CommentLineRole::DelimiterOnly,
            ],
            "outer blanks DelimiterOnly, interior paragraph break Content"
        );

        // Trailing inline block comment excludes preceding code from range; full-line starts at col 0.
        let inline_blk = "let a = 1; /* note */\n    /* full */\n";
        let ib_idx = LineIndex::new(inline_blk);
        let b1_start = inline_blk.find("/* note").expect("b1");
        let b1_end = b1_start + "/* note */".len();
        let b2_start = inline_blk.find("/* full").expect("b2");
        let b2_end = b2_start + "/* full */".len();
        let ib_blocks = merge_comments(
            vec![
                RawComment {
                    byte_range: b1_start..b1_end,
                    start_line: 0,
                    end_line: 0,
                    kind: CommentKind::Block {
                        open: "/*".to_owned(),
                        close: "*/".to_owned(),
                    },
                },
                RawComment {
                    byte_range: b2_start..b2_end,
                    start_line: 1,
                    end_line: 1,
                    kind: CommentKind::Block {
                        open: "/*".to_owned(),
                        close: "*/".to_owned(),
                    },
                },
            ],
            inline_blk,
            &ib_idx,
        );
        assert_eq!(
            ib_blocks[0].range.start.character, 11,
            "inline block range starts at /*"
        );
        assert_eq!(
            ib_blocks[1].range.start.character, 0,
            "full-line indented block range starts at col 0"
        );
    }

    #[test]
    fn multiple_fences_star_dividers_and_build_block_from_raw_edges() {
        // Multiple fenced blocks inside one block comment + star divider outside vs inside fence.
        let src = concat!(
            "/**\n",
            " * Intro\n",
            " * ***\n",
            " * ```\n",
            " * ***\n",
            " * ```\n",
            " * Middle\n",
            " * ~~~\n",
            " * ===\n",
            " * ~~~\n",
            " */",
        );
        let idx = LineIndex::new(src);
        let raw = RawComment {
            byte_range: 0..src.len(),
            start_line: 0,
            end_line: 10,
            kind: CommentKind::Block {
                open: "/**".to_owned(),
                close: "*/".to_owned(),
            },
        };
        let blocks = merge_comments(vec![raw], src, &idx);
        assert_eq!(blocks.len(), 1);
        assert_eq!(
            blocks[0].clean_text, "Intro\n\n```\n***\n```\nMiddle\n~~~\n===\n~~~",
            "*** outside fence breaks paragraph while *** and === inside fences stay intact"
        );
        assert_eq!(
            blocks[0].original_lines[2].role,
            CommentLineRole::DelimiterOnly,
            "star divider outside fence is DelimiterOnly"
        );
        assert_eq!(
            blocks[0].original_lines[4].role,
            CommentLineRole::Content,
            "star divider inside fence stays Content"
        );
        assert_eq!(
            blocks[0].original_lines[8].role,
            CommentLineRole::Content,
            "=== inside second tilde fence stays Content"
        );

        // build_block_from_raw returns None for Block kind and empty/whitespace line bodies,
        // and handles standalone CR + CRLF line endings cleanly.
        let block_kind = RawComment {
            byte_range: 0..src.len(),
            start_line: 0,
            end_line: 10,
            kind: CommentKind::Block {
                open: "/**".to_owned(),
                close: "*/".to_owned(),
            },
        };
        assert_eq!(
            build_block_from_raw(&block_kind, src, &idx),
            None,
            "build_block_from_raw ignores Block variant"
        );

        let cr_raw_src = "// alpha\r// beta\r";
        let cr_idx = LineIndex::new(cr_raw_src);
        let cr_raw = RawComment {
            byte_range: 0..cr_raw_src.len(),
            start_line: 0,
            end_line: 1,
            kind: CommentKind::Line {
                prefix: "//".to_owned(),
            },
        };
        let cr_block = build_block_from_raw(&cr_raw, cr_raw_src, &cr_idx).expect("CR raw block");
        assert_eq!(cr_block.clean_text, "alpha beta");
        assert_eq!(cr_block.original_lines.len(), 2);

        let blank_raw_src = "//   \r\n//\r\n";
        let blank_idx = LineIndex::new(blank_raw_src);
        let blank_raw = RawComment {
            byte_range: 0..blank_raw_src.len(),
            start_line: 0,
            end_line: 1,
            kind: CommentKind::Line {
                prefix: "//".to_owned(),
            },
        };
        assert_eq!(
            build_block_from_raw(&blank_raw, blank_raw_src, &blank_idx),
            None,
            "whitespace-only raw line block returns None"
        );
    }

    #[test]
    fn fenced_code_blocks_handle_tildes_lengths_info_strings_and_unclosed_lines() {
        // CommonMark §4.5: 4-tilde fence ignores 3-tilde and 4-backtick lines inside, closes on 5-tilde.
        // Also tests backtick in tilde info string (valid) vs backtick in backtick info string (not a fence).
        let tilde_src = concat!(
            "/// ~~~~sh `ok`\n",
            "/// ~~~\n",
            "/// ````\n",
            "/// ===\n",
            "/// ~~~~~\n",
            "/// After tilde.\n",
        );
        let t_idx = LineIndex::new(tilde_src);
        let t_raws: Vec<RawComment> = (0..6_u32)
            .map(|line| raw_line(tilde_src, &t_idx, line, 0))
            .collect();
        let t_blocks = merge_comments(t_raws, tilde_src, &t_idx);
        assert_eq!(
            t_blocks[0].clean_text, "~~~~sh `ok`\n~~~\n````\n===\n~~~~~\nAfter tilde.",
            "tilde fence length/char matching and backtick in tilde info string respected"
        );
        assert!(
            t_blocks[0]
                .original_lines
                .iter()
                .all(|m| m.role == CommentLineRole::Content),
            "every tilde fence line including decorative === stays Content"
        );

        // Backtick info string containing backtick is NOT a fence, so following === is decorative.
        let fake_fence = "/// ```bad`info\n/// ===\n/// prose\n";
        let ff_idx = LineIndex::new(fake_fence);
        let ff_raws: Vec<RawComment> = (0..3_u32)
            .map(|line| raw_line(fake_fence, &ff_idx, line, 0))
            .collect();
        let ff_blocks = merge_comments(ff_raws, fake_fence, &ff_idx);
        assert_eq!(
            ff_blocks[0].original_lines[1].role,
            CommentLineRole::DelimiterOnly,
            "=== outside invalid backtick fence is stripped as decorative"
        );

        // Closing fence with trailing text does not close fence; unclosed fence protects to EOF.
        let unclosed_line = "/// ```\n/// ```notclose\n///\n/// ===\n";
        let ul_idx = LineIndex::new(unclosed_line);
        let ul_raws: Vec<RawComment> = (0..4_u32)
            .map(|line| raw_line(unclosed_line, &ul_idx, line, 0))
            .collect();
        let ul_blocks = merge_comments(ul_raws, unclosed_line, &ul_idx);
        assert_eq!(
            ul_blocks[0].clean_text, "```\n```notclose\n\n===",
            "closing fence with trailing text does not close; unclosed fence holds to EOF"
        );

        // Opening fence directly on line 0 of block comment.
        let head_fence = "/* ```rust\n * {\n * }\n * ```\n */";
        let hf_idx = LineIndex::new(head_fence);
        let hf_raw = RawComment {
            byte_range: 0..head_fence.len(),
            start_line: 0,
            end_line: 4,
            kind: CommentKind::Block {
                open: "/*".to_owned(),
                close: "*/".to_owned(),
            },
        };
        let hf_blocks = merge_comments(vec![hf_raw], head_fence, &hf_idx);
        assert_eq!(hf_blocks[0].clean_text, "```rust\n{\n}\n```");
        assert_eq!(
            hf_blocks[0].original_lines[0].role,
            CommentLineRole::Content
        );
        assert_eq!(
            hf_blocks[0].original_lines[4].role,
            CommentLineRole::DelimiterOnly
        );
    }

    #[test]
    fn join_paragraphs_handles_structured_lines_headings_lists_and_abbreviations() {
        let structured = join_paragraphs([
            "Intro line",
            "continues here",
            "\\brief Doxygen backslash tag",
            "@return Result value",
            "@123 not a tag",
            "# Heading 1",
            "###### Heading 6",
            "####### Not heading 7",
            "#NoSpace",
            "- dash item",
            "* star item",
            "+ plus item",
            "1. ordered dot",
            "12) ordered paren",
            "1.nospace",
        ]);
        assert_eq!(
            structured,
            concat!(
                "Intro line continues here\n",
                "\\brief Doxygen backslash tag\n",
                "@return Result value @123 not a tag\n",
                "# Heading 1\n",
                "###### Heading 6 ####### Not heading 7 #NoSpace\n",
                "- dash item\n",
                "* star item\n",
                "+ plus item\n",
                "1. ordered dot\n",
                "12) ordered paren 1.nospace",
            ),
            "structured line break rules match tags, headings 1..=6, and list items"
        );

        // Hard breaks on ASCII & CJK punctuation with closing quotes/brackets vs Latin abbreviations.
        let abbrevs = join_paragraphs([
            "Use tools (e.g.",
            "cargo test) and i.e.",
            "clippy, etc.",
            "A vs.",
            "B.",
            "Finished!\"",
            "中文句子。）",
            "Check metrics.",
            "Next line",
        ]);
        assert_eq!(
            abbrevs,
            concat!(
                "Use tools (e.g. cargo test) and i.e. clippy, etc. A vs. B.\n",
                "Finished!\"\n",
                "中文句子。）\n",
                "Check metrics.\n",
                "Next line",
            ),
            "abbreviations soft-wrap while sentence terminators and words like metrics. hard-break"
        );
    }

    #[test]
    fn helpers_eols_and_content_on_open_close_block_lines() {
        // line_comment_prefix across all supported markers and fallback.
        for (input, expected) in [
            ("//// banner", "//"),
            ("/// doc", "///"),
            ("//! inner", "//!"),
            ("// plain", "//"),
            ("## double hash", "##"),
            ("# single hash", "#"),
            ("-- dash", "--"),
            (";; double semi", ";;"),
            ("; single semi", ";"),
            ("%% double pct", "%%"),
            ("% single pct", "%"),
            ("unknown", "//"),
        ] {
            assert_eq!(
                line_comment_prefix(input),
                expected,
                "line_comment_prefix({input:?})"
            );
        }

        // match_long_bracket_open & format_long_bracket_close.
        assert_eq!(match_long_bracket_open("[["), Some((2, 0)));
        assert_eq!(match_long_bracket_open("[===[rest"), Some((5, 3)));
        assert_eq!(match_long_bracket_open("["), None);
        assert_eq!(match_long_bracket_open("[]"), None);
        assert_eq!(match_long_bracket_open("[=a["), None);
        assert_eq!(match_long_bracket_open(""), None);
        assert_eq!(format_long_bracket_close(0), "]]");
        assert_eq!(format_long_bracket_close(3), "]===]");

        // block_comment_delimiters fallback and StringSpan::from_byte_range edges.
        assert_eq!(
            block_comment_delimiters("plain"),
            ("/*".to_owned(), "*/".to_owned()),
            "unknown block text falls back to /*..*/"
        );
        let sample = "let s = \"😀hi\";";
        let s_idx = LineIndex::new(sample);
        assert_eq!(
            StringSpan::from_byte_range(0..0, sample, "rust", &s_idx),
            None,
            "empty byte range returns None"
        );
        assert_eq!(
            StringSpan::from_byte_range(0..999, sample, "rust", &s_idx),
            None,
            "out-of-bounds byte range returns None"
        );
        let q_start = sample.find('"').expect("quote");
        let q_end = sample.rfind('"').expect("end quote") + 1;
        let span = StringSpan::from_byte_range(q_start..q_end, sample, "rust", &s_idx)
            .expect("valid StringSpan");
        assert_eq!(span.content, "😀hi");
        assert_eq!(span.range.start.character, 8);
        assert_eq!(span.range.end.character, 14);

        // Content directly on opening and closing lines of a CRLF block comment.
        let crlf_block = "/* First line\r\n * Middle line\r\n * Last line */";
        let cb_idx = LineIndex::new(crlf_block);
        let cb_raw = RawComment {
            byte_range: 0..crlf_block.len(),
            start_line: 0,
            end_line: 2,
            kind: CommentKind::Block {
                open: "/*".to_owned(),
                close: "*/".to_owned(),
            },
        };
        let cb_blocks = merge_comments(vec![cb_raw], crlf_block, &cb_idx);
        assert_eq!(
            cb_blocks[0].clean_text, "First line Middle line Last line",
            "CRLF block with text on open & close lines"
        );
        assert!(
            cb_blocks[0]
                .original_lines
                .iter()
                .all(|m| m.role == CommentLineRole::Content),
            "all 3 lines carry prose content"
        );
    }

    #[test]
    fn bom_placement_disabled_merge_and_build_block_comment_guards() {
        // Full-line block comment after line-0 BOM starts at col 1; inline comment after code starts at //.
        let bom_blk = "\u{FEFF}  /* hello bom */";
        let block_idx = LineIndex::new(bom_blk);
        let block_start = bom_blk.find("/*").expect("start");
        let block_results = merge_comments(
            vec![RawComment {
                byte_range: block_start..bom_blk.len(),
                start_line: 0,
                end_line: 0,
                kind: CommentKind::Block {
                    open: "/*".to_owned(),
                    close: "*/".to_owned(),
                },
            }],
            bom_blk,
            &block_idx,
        );
        assert_eq!(block_results[0].range.start.character, 1, "after BOM");

        let bom_inline = "\u{FEFF}let x = 1; // note";
        let inline_idx = LineIndex::new(bom_inline);
        let inline_start = bom_inline.find("//").expect("start");
        let inline_results = merge_comments(
            vec![RawComment {
                byte_range: inline_start..bom_inline.len(),
                start_line: 0,
                end_line: 0,
                kind: CommentKind::Line {
                    prefix: "//".to_owned(),
                },
            }],
            bom_inline,
            &inline_idx,
        );
        assert_eq!(
            inline_results[0].range.start.character, 12,
            "inline range starts at // after BOM + code"
        );

        // MergeLineComments::Disabled splits every line comment, omits blank // lines, keeps block whole.
        let src = "// first\n//\n// second\n/**\n * a\n * b\n */\n";
        let idx = LineIndex::new(src);
        let blk_start = src.find("/**").expect("blk");
        let blk_end = src.find("*/").expect("end") + 2;
        let disabled = merge_comments_with_options(
            vec![
                raw_line(src, &idx, 0, 0),
                raw_line(src, &idx, 1, 0),
                raw_line(src, &idx, 2, 0),
                RawComment {
                    byte_range: blk_start..blk_end,
                    start_line: 3,
                    end_line: 6,
                    kind: CommentKind::Block {
                        open: "/**".to_owned(),
                        close: "*/".to_owned(),
                    },
                },
            ],
            src,
            &idx,
            MergeLineComments::Disabled,
        );
        let texts: Vec<&str> = disabled.iter().map(|b| b.clean_text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["first", "second", "a b"],
            "Disabled mode separates lines, drops empty //, preserves multiline block"
        );

        // build_block_comment guards: Line kind, whitespace-only block, and OOB range return None.
        let line_kind = raw_line(src, &idx, 0, 0);
        assert_eq!(
            build_block_comment(&line_kind, src, &idx),
            None,
            "build_block_comment ignores Line kind"
        );
        let ws_block = "/*  \n *  \n */";
        let ws_idx = LineIndex::new(ws_block);
        assert_eq!(
            build_block_comment(
                &RawComment {
                    byte_range: 0..ws_block.len(),
                    start_line: 0,
                    end_line: 2,
                    kind: CommentKind::Block {
                        open: "/*".to_owned(),
                        close: "*/".to_owned(),
                    },
                },
                ws_block,
                &ws_idx,
            ),
            None,
            "whitespace-only block comment returns None"
        );

        // CJK hard break punctuation & capitalized abbreviations at start of line.
        let cjk_breaks = join_paragraphs([
            "E.g.",
            "example one",
            "I.e.",
            "detail？",
            "问题！",
            "提示：」",
            "分号；》",
            "tail",
        ]);
        assert_eq!(
            cjk_breaks, "E.g. example one I.e. detail？\n问题！\n提示：」\n分号；》\ntail",
            "capitalized E.g./I.e. soft-wrap while CJK terminators with brackets hard-break"
        );
    }
}
