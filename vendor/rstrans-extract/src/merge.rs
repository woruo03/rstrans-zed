//! Adjacent line-comment merging and lossless write-back formatting.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::ops::Range as ByteRange;

use rstrans_protocol::types::{Position, Range};

use crate::line_index::LineIndex;

/// Line terminator convention detected from a comment block's source text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LineEnding {
    /// Unix LF (`\n`).
    #[default]
    Lf,
    /// Windows CRLF (`\r\n`).
    Crlf,
}

impl LineEnding {
    /// Return the wire/source terminator string (`"\n"` or `"\r\n"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::Crlf => "\r\n",
        }
    }
}

/// Syntactic style of a raw extracted comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommentKind {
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
pub struct RawComment {
    /// UTF-8 byte range inside the source document (trailing `\r`/`\n` excluded).
    pub byte_range: ByteRange<usize>,
    /// Zero-based starting line number.
    pub start_line: u32,
    /// Zero-based ending line number (inclusive).
    pub end_line: u32,
    /// Comment delimiter style.
    pub kind: CommentKind,
    /// Raw comment source text matching `byte_range`.
    pub text: String,
}

/// Role of a line inside a [`CommentBlock`] for Browse Mode reflow alignment.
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
    /// Leading indentation emitted when reconstructing this line.
    pub indent: String,
    /// Comment marker prefix on this line (e.g. `"//"`, `"///"`, `"/*"`, `"*"`).
    pub prefix: String,
    /// UTF-16 range covering this line's comment span (excluding leading indent so Browse replace preserves indentation).
    pub range: Range,
    /// Whether this line contains translatable prose or only block delimiters.
    pub role: CommentLineRole,
}

/// Merged logical comment block ready for translation and write-back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentBlock {
    /// UTF-8 byte range covering the entire merged block.
    pub byte_range: ByteRange<usize>,
    /// UTF-16 range covering the entire merged block.
    pub range: Range,
    /// Zero-based starting line index.
    pub start_line: u32,
    /// Zero-based ending line index (inclusive).
    pub end_line: u32,
    /// Delimiter style of the comment block.
    pub kind: CommentKind,
    /// Leading indentation shared by the block (empty for trailing inline comments).
    pub indent: String,
    /// Extracted natural-language content with comment markers stripped.
    ///
    /// Paragraph breaks from blank comment lines are preserved as `"\n\n"`.
    pub clean_text: String,
    /// Source line terminator style (`\n` vs `\r\n`) preserved during write-back.
    pub line_ending: LineEnding,
    /// Original line-by-line metadata aligned with source lines.
    pub original_lines: Vec<CommentLineMeta>,
}

/// Unquoted string literal span extracted from a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StringSpan {
    /// UTF-8 byte range of the full literal token (including quotes).
    pub byte_range: ByteRange<usize>,
    /// UTF-16 range of the full literal token.
    pub range: Range,
    /// Raw literal text including outer quotes/prefixes.
    pub raw_text: String,
    /// Literal text with outer quotes/prefixes stripped.
    pub content: String,
}

#[derive(Debug, Clone)]
struct PendingLine<'a> {
    start_line: u32,
    end_line: u32,
    byte_end: usize,
    indent: String,
    prefix: String,
    body: &'a str,
    line_range: Range,
    block_byte_start: usize,
    block_start_pos: Position,
    placement: LinePlacement,
    line_ending: LineEnding,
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
pub fn merge_comments(
    raw_comments: Vec<RawComment>,
    text: &str,
    line_index: &LineIndex,
) -> Vec<CommentBlock> {
    merge_comments_with_options(raw_comments, text, line_index, MergeLineComments::Enabled)
}

/// Merge (or keep separate) line comments according to `merge_adjacent`.
pub fn merge_comments_with_options(
    raw_comments: Vec<RawComment>,
    text: &str,
    line_index: &LineIndex,
    merge_adjacent: MergeLineComments,
) -> Vec<CommentBlock> {
    let mut blocks = Vec::new();
    let mut group: Vec<PendingLine<'_>> = Vec::new();

    for raw in raw_comments {
        let RawComment {
            byte_range,
            start_line,
            end_line,
            kind,
            text: raw_text,
        } = raw;
        match kind {
            CommentKind::Line { prefix } if start_line == end_line => {
                let pending =
                    build_pending_line(byte_range, start_line, end_line, prefix, text, line_index);
                let can_merge = match (merge_adjacent, group.last()) {
                    (MergeLineComments::Enabled, Some(prev)) => {
                        prev.placement == LinePlacement::FullLine
                            && pending.placement == LinePlacement::FullLine
                            && prev.end_line.checked_add(1) == Some(pending.start_line)
                            && pending.indent == prev.indent
                            && pending.prefix == prev.prefix
                    }
                    _ => false,
                };
                if !can_merge {
                    flush_line_group(&mut group, &mut blocks);
                }
                group.push(pending);
            }
            CommentKind::Line { prefix } => {
                flush_line_group(&mut group, &mut blocks);
                let reconstructed = RawComment {
                    byte_range,
                    start_line,
                    end_line,
                    kind: CommentKind::Line { prefix },
                    text: raw_text,
                };
                if let Some(block) = build_block_from_raw(&reconstructed, text, line_index) {
                    blocks.push(block);
                }
            }
            CommentKind::Block { open, close } => {
                flush_line_group(&mut group, &mut blocks);
                let reconstructed = RawComment {
                    byte_range,
                    start_line,
                    end_line,
                    kind: CommentKind::Block { open, close },
                    text: raw_text,
                };
                if let Some(block) = build_block_comment(&reconstructed, text, line_index) {
                    blocks.push(block);
                }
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

fn detect_line_ending(
    text: &str,
    line_index: &LineIndex,
    start_line: u32,
    end_line: u32,
) -> LineEnding {
    for line_no in start_line..=end_line {
        if let (Some(content), Some(full)) = (
            line_index.line_byte_range(line_no),
            line_index.line_full_byte_range(line_no),
        ) && full.end >= content.end + 2
            && text.as_bytes().get(content.end..content.end + 2) == Some(b"\r\n")
        {
            return LineEnding::Crlf;
        }
    }
    LineEnding::Lf
}

fn leading_ws_offset(text: &str, start: usize, end: usize) -> usize {
    let slice = text.get(start..end).unwrap_or("");
    let lead_ws = slice
        .bytes()
        .take_while(|b| matches!(b, b' ' | b'\t'))
        .count();
    (start + lead_ws).min(end)
}

fn compute_line_placement(
    text: &str,
    line_index: &LineIndex,
    start_line: u32,
    start_byte: usize,
    end_byte: usize,
) -> (LinePlacement, String, usize) {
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
        (LinePlacement::FullLine, before.to_owned(), content_start)
    } else {
        (LinePlacement::TrailingInline, String::new(), start_byte)
    }
}

fn build_pending_line<'a>(
    byte_range: ByteRange<usize>,
    start_line: u32,
    end_line: u32,
    prefix: String,
    text: &'a str,
    line_index: &LineIndex,
) -> PendingLine<'a> {
    let (placement, indent, block_byte_start) = compute_line_placement(
        text,
        line_index,
        start_line,
        byte_range.start,
        byte_range.end,
    );
    let block_start_pos = match placement {
        LinePlacement::FullLine => line_index.offset_to_position(block_byte_start),
        LinePlacement::TrailingInline => line_index.offset_to_position(byte_range.start),
    };
    // Preserve leading indentation in Browse replace decorations by starting `line_range`
    // at the comment delimiter itself, while `block_start_pos` remains column 0 (or after
    // a leading UTF-8 BOM on line 0) for full-line `translate/replace` write-back.
    let line_start_pos = line_index.offset_to_position(byte_range.start);
    let end_pos = line_index.offset_to_position(byte_range.end);
    let raw_slice = text.get(byte_range.start..byte_range.end).unwrap_or("");
    let body = raw_slice
        .strip_prefix(prefix.as_str())
        .unwrap_or(raw_slice)
        .trim();
    let line_ending = detect_line_ending(text, line_index, start_line, end_line);

    PendingLine {
        start_line,
        end_line,
        byte_end: byte_range.end,
        indent,
        prefix,
        body,
        line_range: Range {
            start: line_start_pos,
            end: end_pos,
        },
        block_byte_start,
        block_start_pos,
        placement,
        line_ending,
    }
}

fn finalize_line_group(group: &mut Vec<PendingLine<'_>>) -> Option<CommentBlock> {
    if group.is_empty() {
        return None;
    }
    let mut active_fence: Option<(char, usize)> = None;
    let mut filtered_bodies: Vec<&str> = Vec::with_capacity(group.len());
    let mut decorative_outside_fence: Vec<bool> = Vec::with_capacity(group.len());
    for line in group.iter() {
        let trimmed = line.body.trim();
        if let Some((fc, min_len)) = active_fence {
            if is_closing_fence_delim(trimmed, fc, min_len) {
                active_fence = None;
            }
            filtered_bodies.push(line.body);
            decorative_outside_fence.push(false);
        } else if let Some(fence) = opening_fence_delim(trimmed) {
            active_fence = Some(fence);
            filtered_bodies.push(line.body);
            decorative_outside_fence.push(false);
        } else if is_decorative_comment_line(line.body) {
            filtered_bodies.push("");
            decorative_outside_fence.push(true);
        } else {
            filtered_bodies.push(line.body);
            decorative_outside_fence.push(false);
        }
    }
    let clean_text = join_paragraphs(filtered_bodies.iter().copied());
    if clean_text.trim().is_empty() {
        group.clear();
        return None;
    }

    let first_content = filtered_bodies.iter().position(|b| !b.is_empty());
    let last_content = filtered_bodies.iter().rposition(|b| !b.is_empty());
    let first = &group[0];
    let last = &group[group.len() - 1];
    let byte_range = first.block_byte_start..last.byte_end;
    let range = Range {
        start: first.block_start_pos,
        end: last.line_range.end,
    };
    let start_line = first.start_line;
    let end_line = last.end_line;
    let line_ending = if group.iter().any(|l| l.line_ending == LineEnding::Crlf) {
        LineEnding::Crlf
    } else {
        LineEnding::Lf
    };

    let original_lines: Vec<CommentLineMeta> = group
        .drain(..)
        .enumerate()
        .map(|(idx, line)| {
            let is_decorative = decorative_outside_fence.get(idx).copied().unwrap_or(false);
            let role = match (first_content, last_content) {
                (Some(lo), Some(hi)) if idx >= lo && idx <= hi && !is_decorative => {
                    CommentLineRole::Content
                }
                _ => CommentLineRole::DelimiterOnly,
            };
            CommentLineMeta {
                line: line.start_line,
                indent: line.indent,
                prefix: line.prefix,
                range: line.line_range,
                role,
            }
        })
        .collect();

    let (block_prefix, block_indent) = original_lines.first().map_or_else(
        || (String::new(), String::new()),
        |first_meta| (first_meta.prefix.clone(), first_meta.indent.clone()),
    );

    Some(CommentBlock {
        byte_range,
        range,
        start_line,
        end_line,
        kind: CommentKind::Line {
            prefix: block_prefix,
        },
        indent: block_indent,
        clean_text,
        line_ending,
        original_lines,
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
    let raw_lines: Vec<&str> = raw.text.lines().collect();
    let stripped_bodies: Vec<&str> = raw_lines
        .iter()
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
    let (_, indent, start_byte) = compute_line_placement(
        text,
        line_index,
        raw.start_line,
        raw.byte_range.start,
        raw.byte_range.end,
    );
    let range = line_index.byte_range_to_range(start_byte..raw.byte_range.end);
    let mut active_fence: Option<(char, usize)> = None;
    let original_lines = (raw.start_line..=raw.end_line)
        .enumerate()
        .filter_map(|(offset, line_no)| {
            let lb = line_index.line_byte_range(line_no)?;
            let start_off = if line_no == raw.start_line {
                raw.byte_range.start
            } else {
                leading_ws_offset(text, lb.start, lb.end)
            };
            let end_off = if line_no == raw.end_line {
                raw.byte_range.end.min(lb.end)
            } else {
                lb.end
            };
            let body = stripped_bodies.get(offset).copied().unwrap_or("");
            let role = if let Some((fc, min_len)) = active_fence {
                if is_closing_fence_delim(body, fc, min_len) {
                    active_fence = None;
                }
                CommentLineRole::Content
            } else if let Some(fence) = opening_fence_delim(body) {
                active_fence = Some(fence);
                CommentLineRole::Content
            } else if body.is_empty() || is_decorative_comment_line(body) {
                CommentLineRole::DelimiterOnly
            } else {
                CommentLineRole::Content
            };
            Some(CommentLineMeta {
                line: line_no,
                indent: indent.clone(),
                prefix: prefix.clone(),
                range: line_index.byte_range_to_range(start_off..end_off),
                role,
            })
        })
        .collect();
    let line_ending = detect_line_ending(text, line_index, raw.start_line, raw.end_line);

    Some(CommentBlock {
        byte_range: start_byte..raw.byte_range.end,
        range,
        start_line: raw.start_line,
        end_line: raw.end_line,
        kind: CommentKind::Line {
            prefix: prefix.clone(),
        },
        indent,
        clean_text,
        line_ending,
        original_lines,
    })
}

fn build_block_comment(
    raw: &RawComment,
    text: &str,
    line_index: &LineIndex,
) -> Option<CommentBlock> {
    let CommentKind::Block { open, close } = &raw.kind else {
        return None;
    };

    let (_, indent, block_byte_start) = compute_line_placement(
        text,
        line_index,
        raw.start_line,
        raw.byte_range.start,
        raw.byte_range.end,
    );

    let after_open = raw.text.strip_prefix(open.as_str()).unwrap_or(&raw.text);
    let inner = after_open
        .strip_suffix(close.as_str())
        .unwrap_or(after_open);

    let (bodies, line_prefixes, line_roles) = split_block_comment_lines(inner, open, close);

    let clean_text = join_paragraphs(bodies.iter().copied());
    if clean_text.trim().is_empty() {
        return None;
    }

    let original_lines =
        build_block_line_metas(raw, text, line_index, &indent, line_prefixes, &line_roles);
    let line_ending = detect_line_ending(text, line_index, raw.start_line, raw.end_line);

    Some(CommentBlock {
        byte_range: block_byte_start..raw.byte_range.end,
        range: line_index.byte_range_to_range(block_byte_start..raw.byte_range.end),
        start_line: raw.start_line,
        end_line: raw.end_line,
        kind: CommentKind::Block {
            open: open.clone(),
            close: close.clone(),
        },
        indent,
        clean_text,
        line_ending,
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
) -> (Vec<&'a str>, Vec<String>, Vec<CommentLineRole>) {
    let mut bodies = Vec::new();
    let mut line_prefixes = Vec::new();
    let mut line_roles = Vec::new();
    let allow_stars = supports_star_margin(open);
    let split_lines: Vec<&'a str> = inner.split('\n').collect();
    let total = split_lines.len();

    let mut active_fence: Option<(char, usize)> = None;
    for (idx, piece) in split_lines.into_iter().enumerate() {
        let piece = piece.strip_suffix('\r').unwrap_or(piece);
        let trimmed = piece.trim();
        if idx == 0 {
            line_prefixes.push(open.to_owned());
            let head = if total == 1 && allow_stars {
                trimmed.trim_end_matches('*').trim()
            } else {
                trimmed
            };
            if let Some(fence) = opening_fence_delim(head) {
                active_fence = Some(fence);
                bodies.push(head);
                line_roles.push(CommentLineRole::Content);
            } else if !head.is_empty() && !is_decorative_comment_line(head) {
                bodies.push(head);
                line_roles.push(CommentLineRole::Content);
            } else {
                line_roles.push(CommentLineRole::DelimiterOnly);
            }
        } else if idx + 1 == total
            && (trimmed.is_empty() || (allow_stars && trimmed.trim_start_matches('*').is_empty()))
        {
            line_prefixes.push(close.to_owned());
            line_roles.push(CommentLineRole::DelimiterOnly);
        } else {
            let body = if allow_stars && let Some(after_star) = trimmed.strip_prefix('*') {
                line_prefixes.push("*".to_owned());
                after_star.trim()
            } else {
                line_prefixes.push(String::new());
                trimmed
            };
            if let Some((fc, min_len)) = active_fence {
                if is_closing_fence_delim(body, fc, min_len) {
                    active_fence = None;
                }
                bodies.push(body);
                line_roles.push(CommentLineRole::Content);
            } else if let Some(fence) = opening_fence_delim(body) {
                active_fence = Some(fence);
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
    text: &str,
    line_index: &LineIndex,
    indent: &str,
    line_prefixes: Vec<String>,
    line_roles: &[CommentLineRole],
) -> Vec<CommentLineMeta> {
    let mut original_lines = Vec::new();
    let mut prefixes_iter = line_prefixes.into_iter();
    for line_no in raw.start_line..=raw.end_line {
        let idx = usize::try_from(line_no.saturating_sub(raw.start_line)).unwrap_or(0);
        let lb = line_index
            .line_byte_range(line_no)
            .unwrap_or(raw.byte_range.start..raw.byte_range.end);
        let end_off = if line_no == raw.end_line {
            raw.byte_range.end.min(lb.end)
        } else {
            lb.end
        };
        let start_off = if line_no == raw.start_line {
            raw.byte_range.start.min(end_off)
        } else {
            leading_ws_offset(text, lb.start, end_off)
        };
        let prefix = prefixes_iter.next().unwrap_or_default();
        let role = line_roles
            .get(idx)
            .copied()
            .unwrap_or(CommentLineRole::Content);
        original_lines.push(CommentLineMeta {
            line: line_no,
            indent: indent.to_owned(),
            prefix,
            range: line_index.byte_range_to_range(start_off..end_off),
            role,
        });
    }
    original_lines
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

/// Return `true` when a comment line starts a structured item (Doxygen/JSDoc `@tag`
/// or `\tag`, Markdown heading, or list item) that must stay on its own line.
/// Return whether `trimmed` starts a bullet (`- `, `* `, `+ `) or ordered (`1. `, `1) `) list item.
pub(crate) fn is_markdown_list_item(trimmed: &str) -> bool {
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return true;
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0
        && trimmed
            .get(digits..)
            .is_some_and(|after| after.starts_with(". ") || after.starts_with(") "))
}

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

/// Return `true` when `text` ends with sentence/clause-terminating punctuation
/// (excluding common Latin abbreviations like `e.g.`, `i.e.`, `etc.`, `vs.`),
/// indicating an intentional hard line break rather than an 80-column soft wrap.
fn ends_with_hard_line_break(text: &str) -> bool {
    let tail = text
        .trim_end()
        .trim_end_matches(['"', '\'', ')', ']', '”', '’', '）', '》', '」']);
    if tail.ends_with("e.g.")
        || tail.ends_with("i.e.")
        || tail.ends_with("etc.")
        || tail.ends_with("vs.")
        || tail.ends_with("E.g.")
        || tail.ends_with("I.e.")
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
    let mut active_fence: Option<(char, usize)> = None;
    let mut just_closed_fence = false;

    for line in lines {
        let trimmed = line.trim();
        if let Some((fc, min_len)) = active_fence {
            if !current.is_empty() {
                current.push('\n');
            }
            current.push_str(trimmed);
            if is_closing_fence_delim(trimmed, fc, min_len) {
                active_fence = None;
                just_closed_fence = true;
            }
            continue;
        }
        if let Some(fence) = opening_fence_delim(trimmed) {
            active_fence = Some(fence);
            just_closed_fence = false;
            if !current.is_empty() {
                current.push('\n');
            }
            current.push_str(trimmed);
            continue;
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

/// Reconstruct a translated comment while preserving original indentation, line endings,
/// and comment markers, and neutralizing embedded block closing delimiters.
pub fn format_comment_replacement(block: &CommentBlock, translated: &str) -> String {
    let eol = block.line_ending.as_str();
    match &block.kind {
        CommentKind::Line { prefix } => {
            let mut out =
                String::with_capacity(translated.len() + prefix.len() + block.indent.len() + 4);
            for (idx, raw_line) in translated.split('\n').enumerate() {
                if idx > 0 {
                    out.push_str(eol);
                }
                let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
                if line.trim().is_empty() {
                    let _ = write!(out, "{}{prefix}", block.indent);
                } else {
                    let _ = write!(out, "{}{prefix} {line}", block.indent);
                }
            }
            out
        }
        CommentKind::Block { open, close } => {
            let lines: Vec<Cow<'_, str>> = translated
                .split('\n')
                .map(|l| sanitize_block_delimiters(l.strip_suffix('\r').unwrap_or(l), open, close))
                .collect();
            if lines.len() <= 1 && block.start_line == block.end_line {
                let single = lines.first().map_or("", |s| s.trim());
                return format!("{}{open} {single} {close}", block.indent);
            }

            let uses_star_margin = supports_star_margin(open)
                && block
                    .original_lines
                    .iter()
                    .skip(1)
                    .any(|meta| meta.prefix == "*");
            let mut out = String::new();
            let _ = write!(out, "{}{open}{eol}", block.indent);
            for line in lines {
                if line.trim().is_empty() {
                    if uses_star_margin {
                        let _ = write!(out, "{} *{eol}", block.indent);
                    } else {
                        out.push_str(eol);
                    }
                } else if uses_star_margin {
                    let _ = write!(out, "{} * {line}{eol}", block.indent);
                } else {
                    let _ = write!(out, "{} {line}{eol}", block.indent);
                }
            }
            if uses_star_margin {
                let _ = write!(out, "{} {close}", block.indent);
            } else {
                let _ = write!(out, "{}{close}", block.indent);
            }
            out
        }
    }
}

fn nested_open_delimiter(open: &str) -> Option<&'static str> {
    match open {
        "/*" | "/**" | "/*!" => Some("/*"),
        "{-" => Some("{-"),
        "#|" => Some("#|"),
        "(*" => Some("(*"),
        _ => None,
    }
}

fn neutralize_delimiter(text: &mut Cow<'_, str>, delim: &str) {
    if delim.len() < 2 || !text.contains(delim) {
        return;
    }
    let split_at = line_safe_split_len(delim);
    let safe = format!("{} {}", &delim[..split_at], &delim[split_at..]);
    if safe.contains(delim) {
        return;
    }
    let mut owned = text.replace(delim, &safe);
    while owned.contains(delim) {
        owned = owned.replace(delim, &safe);
    }
    *text = Cow::Owned(owned);
}

fn sanitize_block_delimiters<'a>(line: &'a str, open: &str, close: &str) -> Cow<'a, str> {
    let mut out = Cow::Borrowed(line);
    neutralize_delimiter(&mut out, close);
    if let Some(nested_open) = nested_open_delimiter(open) {
        neutralize_delimiter(&mut out, nested_open);
    }
    out
}

fn line_safe_split_len(close: &str) -> usize {
    close.chars().next().map_or(0, char::len_utf8)
}

/// Classify a raw line-comment prefix (longest matching marker wins).
///
/// Runs of 4+ slashes (`////`) are classified as plain `"//"` banner comments
/// rather than `"///"` doc comments.
pub fn line_comment_prefix(raw: &str) -> String {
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

/// Classify a raw block-comment opening and closing delimiter pair.
pub fn block_comment_delimiters(raw: &str) -> (String, String) {
    if let Some(rest) = raw.strip_prefix("--[") {
        let eq_count = rest.bytes().take_while(|&b| b == b'=').count();
        if rest.as_bytes().get(eq_count) == Some(&b'[') {
            let open_len = 3 + eq_count + 1;
            let open = raw[..open_len].to_owned();
            let mut close = String::with_capacity(eq_count + 2);
            close.push(']');
            for _ in 0..eq_count {
                close.push('=');
            }
            close.push(']');
            return (open, close);
        }
    }
    for (open, close) in [
        ("/**", "*/"),
        ("/*!", "*/"),
        ("/*", "*/"),
        ("<!--", "-->"),
        ("--[[", "]]"),
        ("{-", "-}"),
        ("#|", "|#"),
        ("<#", "#>"),
        ("(*", "*)"),
    ] {
        // Avoid matching empty `/**/` as `open = "/**"` (3 + 2 = 5 > 4 bytes).
        if raw.starts_with(open) && (!raw.ends_with(close) || raw.len() >= open.len() + close.len())
        {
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
            text: line_str.to_owned(),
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
        assert_eq!(block.indent, "    ", "indent preserved");
        assert_eq!(
            format_comment_replacement(block, "第一句\n\n第二段"),
            "    // 第一句\n    //\n    // 第二段",
            "write-back preserves indent and prefix"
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
            blocks[0].kind,
            CommentKind::Line {
                prefix: "///".to_owned()
            },
            "doc comment prefix kept"
        );
        assert_eq!(
            format_comment_replacement(&blocks[0], "文档第一行\n文档第二行"),
            "/// 文档第一行\n/// 文档第二行",
            "doc comment prefix preserved on write-back"
        );
    }

    #[test]
    fn does_not_merge_trailing_inline_comments() {
        let src = "let a = 1; // alpha\nlet b = 2; // beta\n";
        let idx = LineIndex::new(src);
        let raw = vec![raw_line(src, &idx, 0, 11), raw_line(src, &idx, 1, 11)];

        let blocks = merge_comments(raw, src, &idx);
        assert_eq!(blocks.len(), 2, "trailing inline comments stay separate");
        assert_eq!(
            format_comment_replacement(&blocks[0], "甲"),
            "// 甲",
            "trailing comment replacement has no leading indent"
        );
        assert_eq!(
            idx.slice_range(src, blocks[0].range),
            Ok("// alpha"),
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
            text: "/* Hello world */".to_owned(),
        }];
        let single_blocks = merge_comments(single_raw, single_src, &single_idx);
        assert_eq!(
            format_comment_replacement(&single_blocks[0], "你好世界"),
            "  /* 你好世界 */",
            "single-line block formatting"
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
            text: multi_src[2..].to_owned(),
        }];
        let multi_blocks = merge_comments(multi_raw, multi_src, &multi_idx);
        assert_eq!(
            multi_blocks[0].clean_text, "First line second line",
            "jsdoc star margins stripped"
        );
        assert_eq!(
            format_comment_replacement(&multi_blocks[0], "第一行\n第二行"),
            "  /**\n   * 第一行\n   * 第二行\n   */",
            "jsdoc star margins preserved"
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
            text: "/**/".to_owned(),
        }];
        assert!(
            merge_comments(empty_raw, "/**/", &empty_idx).is_empty(),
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
            text: unterm_src.to_owned(),
        }];
        let unterm_blocks = merge_comments(unterm_raw, unterm_src, &unterm_idx);
        assert_eq!(
            unterm_blocks[0].clean_text, "hello world",
            "unterminated block comment must strip opening delimiter"
        );

        // Indented full-line comment: block.range starts at col 0, line_meta.range starts after indent.
        let src = "    // first line\n    // second line\n";
        let idx = LineIndex::new(src);
        let raws = vec![raw_line(src, &idx, 0, 4), raw_line(src, &idx, 1, 4)];
        let merged =
            merge_comments_with_options(raws.clone(), src, &idx, MergeLineComments::Enabled);
        assert_eq!(merged.len(), 1, "merged mode groups adjacent lines");
        assert_eq!(
            merged[0].range.start.character, 0,
            "block.range starts at col 0 for replace write-back"
        );
        assert_eq!(
            merged[0].original_lines[0].range.start.character, 4,
            "line meta range preserves leading indent"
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
            text: html.to_owned(),
        }];
        let html_blocks = merge_comments(html_raw, html, &html_idx);
        assert_eq!(
            html_blocks[0].clean_text, "* bullet",
            "HTML bullet asterisk kept"
        );
        assert_eq!(
            format_comment_replacement(&html_blocks[0], "* 项目"),
            "<!--\n * 项目\n-->",
            "no bogus Javadoc star margin injected into HTML comment"
        );

        // Embedded closing delimiter in translated text is neutralized.
        let c_src = "/* hello */";
        let c_idx = LineIndex::new(c_src);
        let c_raw = vec![RawComment {
            byte_range: 0..c_src.len(),
            start_line: 0,
            end_line: 0,
            kind: CommentKind::Block {
                open: "/*".to_owned(),
                close: "*/".to_owned(),
            },
            text: c_src.to_owned(),
        }];
        let c_blocks = merge_comments(c_raw, c_src, &c_idx);
        assert_eq!(
            format_comment_replacement(&c_blocks[0], "use a */ b"),
            "/* use a * / b */",
            "embedded */ neutralized to prevent breakout"
        );

        // CRLF line endings preserved on write-back.
        let crlf_src = "// line 1\r\n// line 2\r\n";
        let crlf_idx = LineIndex::new(crlf_src);
        let crlf_raw = vec![
            raw_line(crlf_src, &crlf_idx, 0, 0),
            raw_line(crlf_src, &crlf_idx, 1, 0),
        ];
        let crlf_blocks = merge_comments(crlf_raw, crlf_src, &crlf_idx);
        assert_eq!(
            crlf_blocks[0].line_ending,
            LineEnding::Crlf,
            "CRLF detected"
        );
        assert_eq!(
            format_comment_replacement(&crlf_blocks[0], "行1\n行2"),
            "// 行1\r\n// 行2",
            "CRLF preserved in formatted output"
        );

        // Indented multiline raw line comment preserves indent exclusion on line 0.
        let ml_src = "    // first\n    // second";
        let ml_idx = LineIndex::new(ml_src);
        let ml_raw = vec![RawComment {
            byte_range: 4..ml_src.len(),
            start_line: 0,
            end_line: 1,
            kind: CommentKind::Line {
                prefix: "//".to_owned(),
            },
            text: ml_src[4..].to_owned(),
        }];
        let ml_blocks = merge_comments(ml_raw, ml_src, &ml_idx);
        assert_eq!(
            ml_blocks[0].original_lines[0].range.start.character, 4,
            "multiline raw line comment line 0 meta excludes indent"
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
            text: dox.to_owned(),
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
    fn sanitizes_nested_block_opening_delimiters() {
        let cases = [
            ("{-", "-}", "foo {- bar -} baz", "{ -", "- }"),
            ("#|", "|#", "foo #| bar |# baz", "# |", "| #"),
            ("(*", "*)", "foo (* bar *) baz", "( *", "* )"),
            ("/**", "*/", "foo /* bar */ baz", "/ *", "* /"),
        ];
        for (open, close, input, expected_open, expected_close) in cases {
            let block = CommentBlock {
                byte_range: 0..10,
                range: Range {
                    start: Position {
                        line: 0,
                        character: 0,
                    },
                    end: Position {
                        line: 0,
                        character: 10,
                    },
                },
                start_line: 0,
                end_line: 0,
                kind: CommentKind::Block {
                    open: open.to_owned(),
                    close: close.to_owned(),
                },
                indent: String::new(),
                clean_text: "orig".to_owned(),
                line_ending: LineEnding::Lf,
                original_lines: Vec::new(),
            };
            let out = format_comment_replacement(&block, input);
            assert!(
                out.contains(expected_open) && out.contains(expected_close),
                "expected {open}/{close} neutralized in: {out}"
            );
        }
    }

    #[test]
    fn build_block_from_raw_trims_indent_and_marks_delimiter_lines() {
        let src = "// line 1 \\\n    // ---\n    // line 2\n";
        let idx = LineIndex::new(src);
        let raw = vec![RawComment {
            byte_range: 0..src.len() - 1,
            start_line: 0,
            end_line: 2,
            kind: CommentKind::Line {
                prefix: "//".to_owned(),
            },
            text: src.trim_end_matches('\n').to_owned(),
        }];
        let blocks = merge_comments(raw, src, &idx);
        assert_eq!(blocks.len(), 1, "single merged multiline line comment");
        assert_eq!(
            blocks[0].original_lines[1].range.start.character, 4,
            "leading whitespace stripped from continuation line range"
        );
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
    fn lua_triple_bracket_neutralized_repeatedly() {
        let block = CommentBlock {
            byte_range: 0..10,
            range: Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: 0,
                    character: 10,
                },
            },
            start_line: 0,
            end_line: 0,
            kind: CommentKind::Block {
                open: "--[[".to_owned(),
                close: "]]".to_owned(),
            },
            indent: String::new(),
            clean_text: "orig".to_owned(),
            line_ending: LineEnding::Lf,
            original_lines: Vec::new(),
        };
        let out = format_comment_replacement(&block, "a ]]] b ]]]] c");
        let body = out
            .strip_prefix("--[[")
            .and_then(|s| s.strip_suffix("]]"))
            .expect("wrapped in lua block comment delimiters");
        assert!(
            !body.contains("]]"),
            "no raw ]] may remain inside Lua block comment body: {body:?}"
        );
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
            text: dec.to_owned(),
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
            text: dstar.to_owned(),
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
            text: single.to_owned(),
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
            text: "// hello bom".to_owned(),
        }];
        let bom_blocks = merge_comments(bom_raw, bom_src, &bom_idx);
        assert_eq!(
            bom_blocks[0].indent, "  ",
            "leading BOM on line 0 ignored when computing full-line indent"
        );
        assert_eq!(
            bom_blocks[0].byte_range.start, 3,
            "block byte_range starts after leading BOM"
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
                    text: line.to_owned(),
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
            text: raw_src.trim_end_matches('\n').to_owned(),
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
            text: block_src.trim_end_matches('\n').to_owned(),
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
}
