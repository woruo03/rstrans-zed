//! CJK-aware visual reflow aligned strictly to original source comment lines.

use rstrans_protocol::types::RenderedCommentLine;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::merge::{CommentBlock, CommentLineRole};

const ELLIPSIS: char = '…';
const MIN_VIEWPORT_CONTENT_WIDTH: usize = 20;
const MIN_ORIGINAL_LINE_CAP: usize = 24;

/// Reflow translated comment prose to fit `block.original_lines.len()` lines
/// within `max_line_width` display columns (CJK = width 2, ASCII = width 1).
///
/// The returned vector always has the exact same length and line numbers as
/// `block.original_lines`. If the wrapped text exceeds the available line count,
/// remaining content is folded onto the final line and truncated with a trailing
/// `…` ellipsis if it exceeds `max_line_width`.
pub fn reflow_translation(
    block: &CommentBlock,
    translated: &str,
    max_line_width: usize,
) -> Vec<RenderedCommentLine> {
    if block.original_lines.is_empty() {
        return Vec::new();
    }
    let width = max_line_width.max(1);
    let wrapped = wrap_translated_lines(translated, width);
    align_wrapped_lines(block, wrapped, width)
}

fn align_wrapped_lines(
    block: &CommentBlock,
    wrapped: Vec<String>,
    width: usize,
) -> Vec<RenderedCommentLine> {
    let target_count = block.original_lines.len();
    if target_count == 0 {
        return Vec::new();
    }

    let content_indices: Vec<usize> = block
        .original_lines
        .iter()
        .enumerate()
        .filter_map(|(idx, meta)| (meta.role == CommentLineRole::Content).then_some(idx))
        .collect();

    let fitted = if !content_indices.is_empty() && content_indices.len() < target_count {
        let content_fitted = fit_into_line_count(wrapped, content_indices.len(), width);
        let mut aligned = vec![String::new(); target_count];
        for (line_idx, text) in content_indices.into_iter().zip(content_fitted) {
            aligned[line_idx] = text;
        }
        aligned
    } else {
        fit_into_line_count(wrapped, target_count, width)
    };

    block
        .original_lines
        .iter()
        .zip(fitted)
        .map(|(meta, text)| RenderedCommentLine {
            line: meta.line,
            text,
        })
        .collect()
}

/// Reflow translated comment prose for below-line viewport display (`CodeLens`).
///
/// Accounts for leading indentation and comment marker width (`// `, `* `, etc.)
/// so the total rendered line stays within `max_line_width` columns and avoids
/// editor horizontal-overflow clamping. For multi-line comment blocks, also
/// respects the original comment's own line width when the translation fits
/// cleanly without truncation.
#[must_use]
pub fn reflow_translation_for_viewport(
    block: &CommentBlock,
    translated: &str,
    max_line_width: usize,
) -> Vec<RenderedCommentLine> {
    let content_metas: Vec<&crate::merge::CommentLineMeta> = block
        .original_lines
        .iter()
        .filter(|meta| meta.role == CommentLineRole::Content)
        .collect();
    let content_count = if content_metas.is_empty() {
        block.original_lines.len()
    } else {
        content_metas.len()
    };

    let chosen_width = if content_count >= 2 {
        let max_overhead = block
            .original_lines
            .iter()
            .filter(|meta| content_metas.is_empty() || meta.role == CommentLineRole::Content)
            .map(|meta| {
                let indent_w = visual_indent_width(&meta.indent);
                let prefix_w = if meta.prefix.is_empty() {
                    0
                } else {
                    meta.prefix.width() + 1
                };
                indent_w + prefix_w
            })
            .max()
            .unwrap_or(0);
        let floor = MIN_VIEWPORT_CONTENT_WIDTH.min(max_line_width.max(1));
        let available_width = max_line_width.saturating_sub(max_overhead).max(floor);

        let orig_max_content = content_metas
            .iter()
            .copied()
            .filter_map(original_line_content_width)
            .max()
            .unwrap_or(0);

        if orig_max_content >= MIN_ORIGINAL_LINE_CAP && orig_max_content < available_width {
            let candidate = wrap_translated_lines(translated, orig_max_content);
            if candidate.len() <= content_count {
                return align_wrapped_lines(block, candidate, orig_max_content);
            }
        }
        available_width
    } else {
        let orig_content = content_metas
            .first()
            .copied()
            .or_else(|| block.original_lines.first())
            .and_then(original_line_content_width)
            .unwrap_or(0);
        max_line_width.max(orig_content).max(1)
    };

    reflow_translation(block, translated, chosen_width)
}

fn original_line_content_width(meta: &crate::merge::CommentLineMeta) -> Option<usize> {
    let span = meta
        .range
        .end
        .character
        .saturating_sub(meta.range.start.character);
    let span_usize = usize::try_from(span).ok()?;
    let prefix_w = if meta.prefix.is_empty() {
        0
    } else {
        meta.prefix.width() + 1
    };
    Some(span_usize.saturating_sub(prefix_w))
}

fn visual_indent_width(indent: &str) -> usize {
    let mut col = 0_usize;
    for ch in indent.chars() {
        if ch == '\t' {
            col += 4 - (col % 4);
        } else {
            col += ch.width().unwrap_or(1);
        }
    }
    col
}

fn wrap_translated_lines(translated: &str, width: usize) -> Vec<String> {
    let mut wrapped: Vec<String> = Vec::new();
    let mut prev_blank = false;
    for raw_line in translated.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line).trim();
        if line.is_empty() {
            if !wrapped.is_empty() && !prev_blank {
                wrapped.push(String::new());
                prev_blank = true;
            }
        } else {
            prev_blank = false;
            wrapped.extend(wrap_paragraph(line, width));
        }
    }
    while wrapped.last().is_some_and(String::is_empty) {
        wrapped.pop();
    }
    wrapped
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Space,
    Word,
    WideChar,
}

fn is_cluster_extender(ch: char) -> bool {
    matches!(
        ch,
        '\u{200D}' // Zero-Width Joiner
        | '\u{FE00}'..='\u{FE0F}' // Variation Selectors
        | '\u{E0100}'..='\u{E01EF}' // Variation Selectors Supplement
        | '\u{1F3FB}'..='\u{1F3FF}' // Emoji skin-tone modifiers
    ) || ch.width().unwrap_or(0) == 0
}

fn next_cluster_end(text: &str, start: usize, first_ch: char) -> usize {
    let base_end = start + first_ch.len_utf8();
    let mut end = base_end;
    let mut expect_zwj_base = first_ch == '\u{200D}';
    for (rel, ch) in text[base_end..].char_indices() {
        if expect_zwj_base {
            end = base_end + rel + ch.len_utf8();
            expect_zwj_base = ch == '\u{200D}';
            continue;
        }
        if is_cluster_extender(ch) {
            end = base_end + rel + ch.len_utf8();
            if ch == '\u{200D}' {
                expect_zwj_base = true;
            }
            continue;
        }
        break;
    }
    end
}

fn tokenize(text: &str) -> Vec<(TokenKind, &str)> {
    let mut tokens = Vec::new();
    let mut pos = 0_usize;

    while pos < text.len() {
        let Some(ch) = text[pos..].chars().next() else {
            break;
        };
        if ch.is_whitespace() {
            let mut end = pos + ch.len_utf8();
            while let Some(next_ch) = text[end..].chars().next() {
                if next_ch.is_whitespace() {
                    end += next_ch.len_utf8();
                } else {
                    break;
                }
            }
            tokens.push((TokenKind::Space, &text[pos..end]));
            pos = end;
        } else {
            let cluster_end = next_cluster_end(text, pos, ch);
            let cluster = &text[pos..cluster_end];
            if cluster.width() >= 2 {
                tokens.push((TokenKind::WideChar, cluster));
                pos = cluster_end;
            } else {
                let mut end = cluster_end;
                while let Some(next_ch) = text[end..].chars().next() {
                    if next_ch.is_whitespace() {
                        break;
                    }
                    let next_end = next_cluster_end(text, end, next_ch);
                    let next_cluster = &text[end..next_end];
                    if next_cluster.width() >= 2 {
                        break;
                    }
                    end = next_end;
                }
                tokens.push((TokenKind::Word, &text[pos..end]));
                pos = end;
            }
        }
    }

    tokens
}

fn wrap_paragraph(paragraph: &str, max_width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0_usize;
    let mut pending_space = false;

    for (kind, token) in tokenize(paragraph) {
        match kind {
            TokenKind::Space => {
                if !current.is_empty() {
                    pending_space = true;
                }
            }
            TokenKind::WideChar => {
                let tok_w = token.width();
                let space_w = usize::from(pending_space && !current.is_empty());
                pending_space = false;
                if !current.is_empty() && current_width + space_w + tok_w > max_width {
                    lines.push(std::mem::take(&mut current));
                    current_width = 0;
                } else if space_w == 1 {
                    current.push(' ');
                    current_width += 1;
                }
                current.push_str(token);
                current_width += tok_w;
            }
            TokenKind::Word => {
                let tok_w = token.width();
                let space_w = usize::from(pending_space && !current.is_empty());
                pending_space = false;
                if !current.is_empty() && current_width + space_w + tok_w <= max_width {
                    if space_w == 1 {
                        current.push(' ');
                        current_width += 1;
                    }
                    current.push_str(token);
                    current_width += tok_w;
                } else if tok_w <= max_width {
                    if !current.is_empty() {
                        lines.push(std::mem::take(&mut current));
                    }
                    current.push_str(token);
                    current_width = tok_w;
                } else {
                    // Single word exceeds max_width: split by grapheme cluster so combining marks stay attached.
                    if !current.is_empty() {
                        lines.push(std::mem::take(&mut current));
                        current_width = 0;
                    }
                    let mut pos = 0_usize;
                    while let Some(ch) = token[pos..].chars().next() {
                        let end = next_cluster_end(token, pos, ch);
                        let cluster = &token[pos..end];
                        let cw = cluster.width();
                        if !current.is_empty() && current_width + cw > max_width {
                            lines.push(std::mem::take(&mut current));
                            current_width = 0;
                        }
                        current.push_str(cluster);
                        current_width += cw;
                        pos = end;
                    }
                }
            }
        }
    }

    if !current.is_empty() {
        lines.push(current);
    }

    lines
}

fn fit_into_line_count(
    mut wrapped: Vec<String>,
    target_count: usize,
    max_width: usize,
) -> Vec<String> {
    if target_count == 0 {
        return Vec::new();
    }
    if wrapped.len() <= target_count {
        wrapped.resize(target_count, String::new());
        return wrapped;
    }

    let mut result: Vec<String> = wrapped.drain(..target_count - 1).collect();
    let mut tail = String::new();
    for piece in wrapped {
        let trimmed = piece.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !tail.is_empty() && needs_space_between(&tail, trimmed) {
            tail.push(' ');
        }
        tail.push_str(trimmed);
    }
    result.push(truncate_with_ellipsis(&tail, max_width));
    result
}

fn truncate_with_ellipsis(text: &str, max_width: usize) -> String {
    if text.width() <= max_width {
        return text.to_owned();
    }
    let ellipsis_w = ELLIPSIS.width().unwrap_or(1);
    let budget = max_width.saturating_sub(ellipsis_w);
    let mut out = String::new();
    let mut used = 0_usize;
    let mut pos = 0_usize;

    while pos < text.len() {
        let Some(ch) = text[pos..].chars().next() else {
            break;
        };
        let end = next_cluster_end(text, pos, ch);
        let cluster = &text[pos..end];
        let cw = cluster.width();
        if used + cw > budget {
            break;
        }
        out.push_str(cluster);
        used += cw;
        pos = end;
    }
    let trimmed_len = out.trim_end().len();
    out.truncate(trimmed_len);
    out.push(ELLIPSIS);
    out
}

fn needs_space_between(left: &str, right: &str) -> bool {
    let Some(last_ch) = left.chars().last() else {
        return false;
    };
    let Some(first_ch) = right.chars().next() else {
        return false;
    };
    last_ch.width().unwrap_or(0) < 2 && first_ch.width().unwrap_or(0) < 2
}

#[cfg(test)]
mod tests {
    use rstrans_protocol::types::{Position, Range};

    use super::*;
    use crate::merge::{CommentKind, CommentLineMeta};

    fn sample_block(line_count: u32) -> CommentBlock {
        let lines = (0..line_count)
            .map(|line| CommentLineMeta {
                line,
                indent: String::new(),
                prefix: "//".to_owned(),
                range: Range {
                    start: Position { line, character: 0 },
                    end: Position {
                        line,
                        character: 20,
                    },
                },
                role: CommentLineRole::Content,
            })
            .collect();
        CommentBlock {
            byte_range: 0..20,
            range: Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: line_count.saturating_sub(1),
                    character: 20,
                },
            },
            start_line: 0,
            end_line: line_count.saturating_sub(1),
            kind: CommentKind::Line {
                prefix: "//".to_owned(),
            },
            indent: String::new(),
            clean_text: String::new(),
            line_ending: crate::merge::LineEnding::Lf,
            original_lines: lines,
        }
    }

    #[test]
    fn wraps_cjk_by_display_width_two() {
        let block = sample_block(3);
        let rendered = reflow_translation(&block, "你好世界测试换行", 8);
        assert_eq!(rendered.len(), 3, "line count matches original block");
        assert_eq!(rendered[0].text, "你好世界", "4 CJK chars = 8 columns");
        assert_eq!(rendered[1].text, "测试换行", "next 4 CJK chars = 8 columns");
        assert_eq!(rendered[2].text, "", "unused line padded empty");
    }

    #[test]
    fn wraps_ascii_without_splitting_words() {
        let block = sample_block(3);
        let rendered = reflow_translation(&block, "alpha beta gamma delta", 11);
        assert_eq!(rendered[0].text, "alpha beta", "10 cols fits");
        assert_eq!(rendered[1].text, "gamma delta", "11 cols fits");
        assert_eq!(rendered[2].text, "", "unused trailing slot");
    }

    #[test]
    fn folds_overflow_with_ellipsis() {
        let block = sample_block(2);
        let rendered = reflow_translation(&block, "one two three four five six", 8);
        assert_eq!(rendered.len(), 2, "strictly preserves 2 lines");
        assert_eq!(rendered[0].text, "one two", "first line normal");
        assert!(
            rendered[1].text.ends_with('…'),
            "overflow line ends with ellipsis: {:?}",
            rendered[1].text
        );
        assert!(
            rendered[1].text.width() <= 8,
            "overflow line respects max_line_width"
        );
    }

    #[test]
    fn preserves_paragraph_blank_line() {
        let block = sample_block(3);
        let rendered = reflow_translation(&block, "第一段\n\n第二段", 20);
        assert_eq!(rendered[0].text, "第一段", "first paragraph");
        assert_eq!(rendered[1].text, "", "blank paragraph separator");
        assert_eq!(rendered[2].text, "第二段", "second paragraph");
    }

    #[test]
    fn skips_delimiter_only_lines_in_multiline_block_comment() {
        let src = "/**\n * Hello world\n */";
        let idx = crate::line_index::LineIndex::new(src);
        let raw = vec![crate::merge::RawComment {
            byte_range: 0..src.len(),
            start_line: 0,
            end_line: 2,
            kind: CommentKind::Block {
                open: "/**".to_owned(),
                close: "*/".to_owned(),
            },
            text: src.to_owned(),
        }];
        let blocks = crate::merge::merge_comments(raw, src, &idx);
        let rendered = reflow_translation(&blocks[0], "你好世界", 20);
        assert_eq!(rendered.len(), 3, "preserves 3 original lines");
        assert_eq!(rendered[0].text, "", "opening delimiter line stays empty");
        assert_eq!(rendered[1].text, "你好世界", "content placed on line 1");
        assert_eq!(rendered[2].text, "", "closing delimiter line stays empty");
    }

    #[test]
    fn preserves_ascii_cjk_spacing_and_keeps_emoji_clusters_intact() {
        let block = sample_block(2);
        let en_cjk = reflow_translation(&block, "hello 世界", 20);
        assert_eq!(
            en_cjk[0].text, "hello 世界",
            "explicit space before CJK preserved"
        );
        let cjk_en = reflow_translation(&block, "世界 hello", 20);
        assert_eq!(
            cjk_en[0].text, "世界 hello",
            "explicit space after CJK preserved"
        );

        let emoji = reflow_translation(&sample_block(3), "👋🏽你好", 2);
        assert_eq!(
            emoji[0].text, "👋🏽",
            "skin-tone modifier stays attached to emoji"
        );
        assert_eq!(
            emoji[1].text, "你",
            "first CJK char wrapped onto second line"
        );
        assert_eq!(
            emoji[2].text, "好",
            "second CJK char wrapped onto third line"
        );

        let truncated = reflow_translation(&sample_block(2), "👋🏽你好", 3);
        assert_eq!(
            truncated[0].text, "👋🏽",
            "narrow width keeps skin-tone emoji cluster intact"
        );
        assert_eq!(
            truncated[1].text, "你…",
            "overflow folds with ellipsis within width 3"
        );
    }

    #[test]
    fn preserves_explicit_single_line_breaks_for_doxygen_tags() {
        let src = "/**\n * Constructor.\n *\n * @param width Width.\n * @param depth Depth.\n * @throws err Error.\n */";
        let idx = crate::line_index::LineIndex::new(src);
        let raw = vec![crate::merge::RawComment {
            byte_range: 0..src.len(),
            start_line: 0,
            end_line: 6,
            kind: CommentKind::Block {
                open: "/**".to_owned(),
                close: "*/".to_owned(),
            },
            text: src.to_owned(),
        }];
        let blocks = crate::merge::merge_comments(raw, src, &idx);
        let translated = "构造器。\n\n@param width 宽度。\n@param depth 深度。\n@throws err 错误。";
        let rendered = reflow_translation(&blocks[0], translated, 80);
        assert_eq!(rendered.len(), 7, "preserves all 7 lines");
        assert_eq!(rendered[0].text, "", "opening /** stays empty");
        assert_eq!(rendered[1].text, "构造器。", "summary on line 1");
        assert_eq!(rendered[2].text, "", "blank separator on line 2");
        assert_eq!(
            rendered[3].text, "@param width 宽度。",
            "first tag on line 3"
        );
        assert_eq!(
            rendered[4].text, "@param depth 深度。",
            "second tag on line 4"
        );
        assert_eq!(
            rendered[5].text, "@throws err 错误。",
            "third tag on line 5"
        );
        assert_eq!(rendered[6].text, "", "closing */ stays empty");
    }

    #[test]
    fn keeps_combining_diacritic_clusters_inside_latin_words() {
        let tokens = tokenize("visit cafe\u{0301}s now");
        assert_eq!(
            tokens,
            vec![
                (TokenKind::Word, "visit"),
                (TokenKind::Space, " "),
                (TokenKind::Word, "cafe\u{0301}s"),
                (TokenKind::Space, " "),
                (TokenKind::Word, "now"),
            ],
            "combining accent cluster must stay attached inside Latin word"
        );
        let wrapped = wrap_paragraph("visit cafe\u{0301}s now", 8);
        assert_eq!(
            wrapped,
            vec!["visit", "cafe\u{0301}s", "now"],
            "word with combining mark must wrap as one unit"
        );
        let overflow = wrap_paragraph("abcde\u{0301}fg", 5);
        assert_eq!(
            overflow,
            vec!["abcde\u{0301}", "fg"],
            "overflowing word must not split combining mark from its base letter"
        );
    }

    #[test]
    fn fit_into_line_count_zero_target_returns_empty() {
        let out = fit_into_line_count(vec!["hello".to_owned(), "world".to_owned()], 0, 80);
        assert!(
            out.is_empty(),
            "zero target_count must return empty Vec without underflow"
        );
    }

    #[test]
    fn viewport_reflow_accounts_for_indent_prefix_and_original_line_width() {
        let line1 = concat!(
            "            // Never accept malformed JSON envelopes ",
            "(e.g. {\"error\":\"...\"}"
        );
        let line2 = "            // wrong-length arrays) as literal translated text.";
        let src = format!("{line1}\n{line2}");
        let idx = crate::line_index::LineIndex::new(&src);
        let raw = vec![
            crate::merge::RawComment {
                byte_range: 12..line1.len(),
                start_line: 0,
                end_line: 0,
                kind: CommentKind::Line {
                    prefix: "//".to_owned(),
                },
                text: line1[12..].to_owned(),
            },
            crate::merge::RawComment {
                byte_range: (line1.len() + 1 + 12)..src.len(),
                start_line: 1,
                end_line: 1,
                kind: CommentKind::Line {
                    prefix: "//".to_owned(),
                },
                text: line2[12..].to_owned(),
            },
        ];
        let blocks = crate::merge::merge_comments(raw, &src, &idx);
        let translated = "永远不要将格式错误的JSON信封（例如 {\"error\":\"...\"} 或长度错误的数组）作为字面翻译文本。";
        let rendered = reflow_translation_for_viewport(&blocks[0], translated, 80);
        assert_eq!(rendered.len(), 2, "preserves 2 lines");
        assert!(
            12 + 3 + rendered[0].text.width() <= line1.len(),
            "first translated line must not exceed original comment column: {:?}",
            rendered[0].text
        );
        assert!(
            !rendered[1].text.ends_with('…'),
            "second line must not truncate when fitting in 2 lines: {:?}",
            rendered[1].text
        );
    }

    #[test]
    fn viewport_reflow_does_not_truncate_single_line_shorter_than_original() {
        let line = concat!(
            "        /// Trigger `reextract_all` serialized behind ",
            "pending `doc/sync`/`doc/close` operations."
        );
        let idx = crate::line_index::LineIndex::new(line);
        let raw = vec![crate::merge::RawComment {
            byte_range: 8..line.len(),
            start_line: 0,
            end_line: 0,
            kind: CommentKind::Line {
                prefix: "///".to_owned(),
            },
            text: line[8..].to_owned(),
        }];
        let blocks = crate::merge::merge_comments(raw, line, &idx);
        let translated =
            "触发`reextract_all`，该序列化操作位于待处理的`doc/sync` / `doc/close`操作之后。";
        let rendered = reflow_translation_for_viewport(&blocks[0], translated, 80);
        assert_eq!(rendered.len(), 1, "preserves 1 line");
        assert_eq!(
            rendered[0].text, translated,
            "single line shorter than original stays untruncated"
        );
    }

    #[test]
    fn viewport_reflow_falls_back_to_available_width_when_original_cap_would_truncate() {
        let line1 = "\t\t// Short first line here";
        let line2 = "\t\t// Short second line";
        let src = format!("{line1}\n{line2}");
        let idx = crate::line_index::LineIndex::new(&src);
        let raw = vec![
            crate::merge::RawComment {
                byte_range: 2..line1.len(),
                start_line: 0,
                end_line: 0,
                kind: CommentKind::Line {
                    prefix: "//".to_owned(),
                },
                text: line1[2..].to_owned(),
            },
            crate::merge::RawComment {
                byte_range: (line1.len() + 1 + 2)..src.len(),
                start_line: 1,
                end_line: 1,
                kind: CommentKind::Line {
                    prefix: "//".to_owned(),
                },
                text: line2[2..].to_owned(),
            },
        ];
        let blocks = crate::merge::merge_comments(raw, &src, &idx);
        let translated =
            "这是一段比原来两行注释加起来更长的译文内容，应当回退到可用宽度以避免被提前截断。";
        let rendered = reflow_translation_for_viewport(&blocks[0], translated, 80);
        assert_eq!(rendered.len(), 2, "preserves 2 lines on fallback width");
        assert!(
            !rendered[1].text.ends_with('…'),
            "fallback to available_width must avoid truncation: {rendered:?}"
        );
    }

    #[test]
    fn viewport_reflow_handles_empty_translation_and_extreme_indent_without_panic() {
        let pad = " ".repeat(120);
        let src = format!("{pad}// Line one\n{pad}// Line two\n");
        let idx = crate::line_index::LineIndex::new(&src);
        let line1_start = 120;
        let line1_end = line1_start + "// Line one".len();
        let line2_start = line1_end + 1 + 120;
        let line2_end = src.len() - 1;
        let raw = vec![
            crate::RawComment {
                byte_range: line1_start..line1_end,
                start_line: 0,
                end_line: 0,
                kind: CommentKind::Line {
                    prefix: "//".to_owned(),
                },
                text: "// Line one".to_owned(),
            },
            crate::RawComment {
                byte_range: line2_start..line2_end,
                start_line: 1,
                end_line: 1,
                kind: CommentKind::Line {
                    prefix: "//".to_owned(),
                },
                text: "// Line two".to_owned(),
            },
        ];
        let blocks = crate::merge::merge_comments(raw, &src, &idx);
        assert!(
            reflow_translation_for_viewport(&blocks[0], "   ", 80)
                .iter()
                .all(|l| l.text.is_empty()),
            "whitespace-only translation renders empty lines"
        );
        let rendered = reflow_translation_for_viewport(&blocks[0], "第一行内容和第二行内容", 40);
        assert!(
            (1..=2).contains(&rendered.len()),
            "rendered lines should fit within 1..=2"
        );
    }
}
