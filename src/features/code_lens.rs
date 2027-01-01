//! `textDocument/codeLens` for above/below-comment summaries and full-text cards.

use std::borrow::Cow;

use lsp_types::{CodeLens, CodeLensParams, Command, Position, Range};
use rstrans_engine::TranslationEngine;
use rstrans_extract::{CommentBlock, CommentLineMeta, CommentLineRole, DocumentSnapshot};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::config::{CodeLensLayout, CodeLensPosition, ZedConfig};
use crate::doc::{DocumentManager, to_lsp_range};
use crate::features::{
    LineSpec, LineSplitMode, collect_block_translation, prepare_comment_block,
    translate_batch_partial_items, truncate_single_line, wrap_to_lines_full,
};

/// LSP `workspace/executeCommand` name triggered when clicking a translated `CodeLens` in Zed.
pub const SHOW_TRANSLATION_COMMAND: &str = "rstrans.showTranslation";

/// Batch-translate eligible comment blocks and emit ready-to-display `CodeLenses` bound to
/// `rstrans.showTranslation`.
pub(crate) async fn handle_code_lens(
    params: &CodeLensParams,
    docs: &DocumentManager,
    engine: &TranslationEngine,
    config: &ZedConfig,
    cancel: CancellationToken,
) -> Vec<CodeLens> {
    if !config.browse.mode.code_lens_enabled() || cancel.is_cancelled() {
        return Vec::new();
    }

    let uri = params.text_document.uri.as_str();
    let Some(snapshot) = docs.snapshot(uri) else {
        return Vec::new();
    };

    let comments = snapshot.comments();
    let total_lines = snapshot.line_count();
    let split_mode = match config.browse.code_lens_layout {
        CodeLensLayout::PerLine => LineSplitMode::PerLine,
        CodeLensLayout::Block => LineSplitMode::DoxygenOnly,
    };
    let mut entries: Vec<PendingLensEntry<'_>> = Vec::with_capacity(comments.len());
    let mut texts = Vec::with_capacity(comments.len());
    for block in comments {
        // Skip trailing inline comments (`let x = 1; // note`) unless explicitly enabled.
        if !config.browse.inline_comment_lens
            && snapshot.has_code_before(block.range.start.line, block.range.start.character)
        {
            continue;
        }
        if let Some((orig, specs)) =
            prepare_comment_block(&block.clean_text, split_mode, &mut texts)
        {
            entries.push(PendingLensEntry {
                block_range: to_lsp_range(block.range),
                block,
                orig,
                specs,
            });
        }
    }
    if texts.is_empty() || cancel.is_cancelled() {
        return Vec::new();
    }

    let Some(partial_items) =
        translate_batch_partial_items(engine, texts, config, cancel, "code_lens").await
    else {
        return Vec::new();
    };

    let mut lenses = Vec::with_capacity(entries.len());
    let mut item_iter = partial_items.into_iter();
    for entry in entries {
        let Some(cleaned) = collect_block_translation(&entry.orig, &entry.specs, &mut item_iter)
        else {
            continue;
        };
        push_block_lenses(&mut lenses, &snapshot, entry, cleaned, total_lines, config);
    }

    lenses
}

fn non_blank_content_lines_from_snapshot(
    snapshot: &DocumentSnapshot,
    lines: &[CommentLineMeta],
) -> Vec<u32> {
    let text = snapshot.text();
    let line_index = snapshot.line_index();
    let mut out = Vec::with_capacity(lines.len());
    for meta in lines {
        if meta.role != CommentLineRole::Content {
            continue;
        }
        let is_blank = line_index.line_byte_range(meta.line).is_some_and(|range| {
            let mut slice = text.get(range).unwrap_or("");
            if meta.line == 0 {
                slice = slice.strip_prefix('\u{FEFF}').unwrap_or(slice);
            }
            let trimmed = slice.trim_start();
            let body = if meta.prefix.is_empty() {
                trimmed
            } else {
                trimmed
                    .strip_prefix(meta.prefix.as_str())
                    .unwrap_or(trimmed)
            };
            body.trim().is_empty()
        });
        if !is_blank {
            out.push(meta.line);
        }
    }
    out
}

struct PendingLensEntry<'a> {
    block_range: Range,
    block: &'a CommentBlock,
    orig: Cow<'a, str>,
    specs: Vec<LineSpec>,
}

fn push_block_lenses(
    lenses: &mut Vec<CodeLens>,
    snapshot: &DocumentSnapshot,
    entry: PendingLensEntry<'_>,
    cleaned: String,
    total_lines: u32,
    config: &ZedConfig,
) {
    let block_range = entry.block_range;
    let orig = entry.orig.into_owned();
    let max_width = config.browse.max_line_width;

    if config.browse.code_lens_layout == CodeLensLayout::PerLine {
        let content_lines =
            non_blank_content_lines_from_snapshot(snapshot, &entry.block.original_lines);
        let target_lines: Vec<u32> = if content_lines.is_empty() {
            (block_range.start.line..=block_range.end.line).collect()
        } else {
            content_lines
        };
        let span_lines = target_lines.len();
        if span_lines > 1 {
            let wrapped = wrap_to_lines_full(&cleaned, max_width, span_lines);
            if wrapped.len() > 1 {
                let wrapped_len = wrapped.len();
                let last_target = target_lines
                    .get(wrapped_len.saturating_sub(1))
                    .copied()
                    .unwrap_or(block_range.end.line);
                let can_shift_below = config.browse.code_lens_position == CodeLensPosition::Below
                    && last_target.saturating_add(1) < total_lines;
                let mut args = Some(vec![Value::String(orig), Value::String(cleaned)]);
                for (offset, (title, raw_line)) in wrapped
                    .into_iter()
                    .zip(target_lines.iter().copied())
                    .enumerate()
                {
                    let line = if can_shift_below {
                        raw_line.saturating_add(1)
                    } else {
                        raw_line.min(total_lines.saturating_sub(1))
                    };
                    let arguments = if offset + 1 == wrapped_len {
                        args.take()
                    } else {
                        args.clone()
                    };
                    lenses.push(CodeLens {
                        range: Range::new(Position::new(line, 0), Position::new(line, 0)),
                        command: Some(Command {
                            title,
                            command: SHOW_TRANSLATION_COMMAND.to_owned(),
                            arguments,
                        }),
                        data: None,
                    });
                }
                return;
            }
        }
    }

    let anchor_range = match config.browse.code_lens_position {
        CodeLensPosition::Above => block_range,
        CodeLensPosition::Below => {
            let next_line = block_range.end.line.saturating_add(1);
            if next_line < total_lines {
                Range::new(Position::new(next_line, 0), Position::new(next_line, 0))
            } else {
                block_range
            }
        }
    };
    let title = truncate_single_line(&cleaned, 0);
    lenses.push(CodeLens {
        range: anchor_range,
        command: Some(Command {
            title,
            command: SHOW_TRANSLATION_COMMAND.to_owned(),
            arguments: Some(vec![Value::String(orig), Value::String(cleaned)]),
        }),
        data: None,
    });
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use lsp_types::{PartialResultParams, TextDocumentIdentifier, Uri, WorkDoneProgressParams};

    use super::*;
    use crate::config::BrowseMode;
    use crate::features::test_helpers::{
        mock_chat_engine, mock_chat_engine_once, mock_chat_status, mount_chat_429, open_test_doc,
        open_test_doc_version, test_doc,
    };

    fn make_params(uri: &str) -> CodeLensParams {
        CodeLensParams {
            text_document: TextDocumentIdentifier {
                uri: Uri::from_str(uri).expect("uri"),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        }
    }

    fn lens_titles(lenses: &[CodeLens]) -> Vec<&str> {
        lenses
            .iter()
            .filter_map(|l| l.command.as_ref().map(|c| c.title.as_str()))
            .collect()
    }

    fn lens_lines(lenses: &[CodeLens]) -> Vec<u32> {
        lenses.iter().map(|l| l.range.start.line).collect()
    }

    #[tokio::test]
    async fn skips_inline_comments_by_default_and_includes_when_enabled() {
        let (_mock, mut cfg, engine) = mock_chat_engine("独立注释").await;
        let uri = "file:///tmp/lens.rs";
        let docs = test_doc(
            uri,
            "rust",
            "// Standalone comment\nlet x = 1; // Trailing comment\n",
        );

        cfg.browse.mode = BrowseMode::Off;
        assert_eq!(
            handle_code_lens(
                &make_params(uri),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new()
            )
            .await
            .len(),
            0,
            "mode=Off must emit no lenses"
        );

        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_position = CodeLensPosition::Above;
        cfg.browse.inline_comment_lens = false;
        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lens_lines(&lenses), vec![0]);
        assert_eq!(lens_titles(&lenses), vec!["独立注释"]);

        cfg.browse.inline_comment_lens = true;
        let lenses_all = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lenses_all.len(), 2);

        // `codeLensPosition: "below"` anchors the lens to `end.line + 1` so Zed renders it below the comment.
        cfg.browse.inline_comment_lens = false;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        let lenses_below = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lens_lines(&lenses_below), vec![1]);
    }

    #[tokio::test]
    async fn per_line_layout_spreads_multiline_comment_translation_across_lines() {
        let (_mock, mut cfg, engine) =
            mock_chat_engine("[\"第一段完整译文。\", \"第二段完整译文。\"]").await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        let uri = "file:///tmp/perline.rs";
        let docs = test_doc(
            uri,
            "rust",
            "/// First paragraph.\n///\n/// Second paragraph.\npub fn demo() {}\n",
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lens_lines(&lenses), vec![1, 3]);
        assert_eq!(
            lens_titles(&lenses),
            vec!["第一段完整译文。", "第二段完整译文。"]
        );
    }

    #[tokio::test]
    async fn per_line_single_wrapped_line_falls_back_to_block_anchor() {
        let (_mock, mut cfg, engine) = mock_chat_engine("单行译文").await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        let uri = "file:///tmp/block_fallback.rs";
        let docs = test_doc(uri, "rust", "/*\n * body\n */\nfn demo() {}\n");

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lenses.len(), 1, "single wrapped line emits one block lens");
        assert_eq!(
            lenses[0].range.start.line, 3,
            "block fallback anchors below closing */ line (line 3)"
        );
    }

    #[tokio::test]
    async fn per_line_below_at_eof_stays_within_document_line_bounds() {
        let (_mock, mut cfg, engine) = mock_chat_engine("第一行译文\n第二行译文").await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        let uri = "file:///tmp/eof_lens.rs";
        // Comment ends on the final line (2 lines total: lines 0 and 1).
        let docs = test_doc(uri, "rust", "// First line at EOF\n// Second line at EOF");

        let total_lines = docs.snapshot(uri).expect("snapshot").line_count();
        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lenses.len(), 2);
        assert!(
            lenses.iter().all(|l| l.range.start.line < total_lines),
            "EOF CodeLens anchors must stay within total_lines={total_lines}: {lenses:?}"
        );
    }

    #[tokio::test]
    async fn block_layout_keeps_full_translation_without_truncating_at_max_line_width() {
        let long_translation = "占位符、代码、URL、格式说明符和术语表保护。 使用基于段的掩码管道，因此早期的规则（围栏代码、行内代码、URL）永远不会被后来的规则（格式说明符、术语表）双重掩码。";
        let (_mock, mut cfg, engine) = mock_chat_engine(long_translation).await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.max_line_width = 80;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        cfg.browse.inline_comment_lens = true;
        cfg.browse.code_lens_layout = CodeLensLayout::Block;

        let uri = "file:///tmp/full_block_lens.rs";
        let docs = test_doc(
            uri,
            "rust",
            concat!(
                "//! Placeholder, code, URL, format-specifier, and glossary term protection.\n",
                "//!\n",
                "//! Uses a segment-based masking pipeline so earlier rules (fenced code, inline code, URLs)\n",
                "//! are never double-masked by later rules (format specifiers, glossary terms).\n",
                "\n",
                "use std::borrow::Cow;\n",
            ),
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lenses.len(), 1, "expected one block lens");
        assert_eq!(
            lenses[0].range.start.line, 4,
            "anchored directly below block"
        );
        let title = lens_titles(&lenses)[0];
        assert!(
            !title.ends_with('…'),
            "CodeLens must never truncate translation with ellipsis: {title}"
        );
        assert_eq!(
            title, long_translation,
            "must preserve complete translation"
        );
    }

    #[tokio::test]
    async fn per_line_layout_overflow_preserves_full_translation_without_ellipsis() {
        let long_translation = "第一行说明了非常非常长的完整语义，包含大量需要完整展示的中文细节，不能因为超过行宽就被截断。第二行补充更多关键行为和约束说明，同样必须完整展示。";
        let (_mock, mut cfg, engine) = mock_chat_engine(long_translation).await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.max_line_width = 80;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;

        let uri = "file:///tmp/full_per_line_lens.rs";
        let docs = test_doc(
            uri,
            "rust",
            "// First very long comment line explaining details and\n// continuing onto the second line adding constraints.\nfn demo() {}\n",
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lenses.len(), 2, "must wrap across the 2 comment lines");
        let combined: String = lens_titles(&lenses).into_iter().collect();
        assert!(
            !combined.contains('…'),
            "perLine CodeLens must not truncate with ellipsis: {combined}"
        );
        assert_eq!(
            combined, long_translation,
            "wrapped lenses must preserve the entire translation"
        );
    }

    #[tokio::test]
    async fn per_line_preserves_sentence_breaks_on_short_lines_and_avoids_doc_block_line_collisions()
     {
        let (_mock, mut cfg, engine) = mock_chat_engine("[\"你好世界！\", \"我回来了。\"]").await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.max_line_width = 80;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;

        let uri = "file:///tmp/cpp_doc_perline.cpp";
        let docs = test_doc(
            uri,
            "cpp",
            concat!(
                "/**\n",
                " * hello world!\n",
                " * i come back.\n",
                " * i come back.\n",
                " */\n",
                "int main() { return 0; }\n",
            ),
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(
            lenses.len(),
            3,
            "short sentence-terminated lines in perLine mode must not collapse into 1 block lens"
        );
        assert_eq!(
            lens_lines(&lenses),
            vec![2, 3, 4],
            "each content line (1, 2, 3) shifts below to distinct lines (2, 3, 4)"
        );
    }

    #[tokio::test]
    async fn per_line_doc_block_overflow_never_exceeds_content_lines_or_collides() {
        let (_mock, mut cfg, engine) = mock_chat_engine(
            "[\"第一行非常非常长的译文内容\", \"第二行非常非常长的译文内容第三行溢出的译文内容\"]",
        )
        .await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.max_line_width = 20;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;

        let uri = "file:///tmp/doc_block_overflow.cpp";
        let docs = test_doc(
            uri,
            "cpp",
            "/**\n * first line.\n * second line.\n */\nint x = 0;\n",
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(
            lenses.len(),
            2,
            "must cap wrapped lenses to content_lines.len() (2), not full block span (4)"
        );
        assert_ne!(
            lenses[0].range.start.line, lenses[1].range.start.line,
            "lenses must never collide on the same anchor line"
        );
        assert_eq!(lens_lines(&lenses), vec![2, 3]);
    }

    #[test]
    fn extract_preserves_sentence_hard_breaks_while_joining_soft_wrapped_cpp_comments() {
        let uri = "file:///tmp/screenshot_repro.cpp";
        let docs = test_doc(
            uri,
            "cpp",
            concat!(
                "#include <iostream>\n",
                "\n",
                "/**\n",
                " * hello world!\n",
                " * it is nice to meet you\n",
                " * i come back.\n",
                " * i come back.\n",
                " * i come back.\n",
                " * i come back.\n",
                " */\n",
                "\n",
                "// i come back. i come back. i come back. i come back. i come back.\n",
                "// it is a nice day.\n",
                "\n",
                "// Exclude ' ' from printf flags so English prose like \"Save 50% of time\" or \"100% done\"\n",
                "// is never misclassified as a format specifier.\n",
            ),
        );
        let snap = docs.snapshot(uri).expect("snapshot");
        let comments = snap.comments();
        assert_eq!(comments.len(), 3);
        assert_eq!(
            comments[0].clean_text,
            "hello world!\nit is nice to meet you i come back.\ni come back.\ni come back.\ni come back."
        );
        assert_eq!(
            comments[1].clean_text,
            "i come back. i come back. i come back. i come back. i come back.\nit is a nice day."
        );
        assert_eq!(
            comments[2].clean_text,
            "Exclude ' ' from printf flags so English prose like \"Save 50% of time\" or \"100% done\" is never misclassified as a format specifier."
        );
    }

    #[tokio::test]
    async fn per_line_sends_separate_batch_items_so_html_providers_cannot_collapse_lines() {
        // Return 2 separate items for the 2-line comment block even without any `<br>` tags.
        let (_mock, mut cfg, engine) =
            mock_chat_engine("[\"我回来了。我回来了。\", \"今天天气真好。\"]").await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.max_line_width = 80;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;

        let uri = "file:///tmp/perline_separate_items.cpp";
        let docs = test_doc(
            uri,
            "cpp",
            "// i come back. i come back.\n// it is a nice day.\nint x = 0;\n",
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lenses.len(), 2, "must emit 2 separate CodeLenses");
        assert_eq!(lens_lines(&lenses), vec![1, 2]);
        assert_eq!(
            lens_titles(&lenses),
            vec!["我回来了。我回来了。", "今天天气真好。"]
        );
    }

    #[tokio::test]
    async fn per_line_preserves_doxygen_tags_and_aligns_across_blank_comment_lines() {
        let (_mock, mut cfg, engine) = mock_chat_engine(
            "[\"草图构造函数。\", \"草图矩阵的宽度。\", \"草图矩阵的深度。\", \"如果宽度或深度为零。\"]",
        )
        .await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.max_line_width = 80;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;

        let uri = "file:///tmp/bustub_doxygen_blank.cpp";
        let docs = test_doc(
            uri,
            "cpp",
            concat!(
                "/**\n",
                " * Constructor for the count-min sketch.\n",
                " *\n",
                " * @param width The width of the sketch matrix.\n",
                " * @param depth The depth of the sketch matrix.\n",
                " * @throws std::invalid_argument if width or depth are zero.\n",
                " */\n",
                "template <typename KeyType>\n",
            ),
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        // Line 1 -> below line 2; lines 3, 4, 5 -> below lines 4, 5, 6 (skipping blank `*` line 2).
        assert_eq!(lens_lines(&lenses), vec![2, 4, 5, 6]);
        assert_eq!(
            lens_titles(&lenses),
            vec![
                "草图构造函数。",
                "@param width 草图矩阵的宽度。",
                "@param depth 草图矩阵的深度。",
                "@throws std::invalid_argument 如果宽度或深度为零。",
            ]
        );
    }

    #[tokio::test]
    async fn per_line_keeps_periodless_doxygen_tags_on_separate_lines() {
        let (_mock, mut cfg, engine) =
            mock_chat_engine("[\"构造具有指定尺寸的 count-min 草图\", \"桶数\", \"哈希函数数\"]")
                .await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.max_line_width = 80;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;

        let uri = "file:///tmp/bustub_brief_no_period.cpp";
        let docs = test_doc(
            uri,
            "cpp",
            concat!(
                "  /** @brief Constructs a count-min sketch with specified dimensions\n",
                "   * @param width Number of buckets\n",
                "   * @param depth Number of hash functions\n",
                "   */\n",
                "  explicit CountMinSketch(uint32_t width, uint32_t depth);\n",
            ),
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lens_lines(&lenses), vec![1, 2, 3]);
        assert_eq!(
            lens_titles(&lenses),
            vec![
                "@brief 构造具有指定尺寸的 count-min 草图",
                "@param width 桶数",
                "@param depth 哈希函数数",
            ]
        );
    }

    #[tokio::test]
    async fn per_line_aligns_bustub_banner_lines_skipping_blank_comment_lines() {
        let (_mock, mut cfg, engine) = mock_chat_engine(
            "[\"巴士浴缸\", \"count_min_sketch.cpp\", \"识别：src/primer/count_min_sketch.cpp\", \"版权所有 (c) 2015-2025，卡内基梅隆大学数据库组\"]",
        )
        .await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.max_line_width = 80;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;

        let uri = "file:///tmp/bustub_banner.cpp";
        let docs = test_doc(
            uri,
            "cpp",
            concat!(
                "//===----------------------------------------------------------------------===//\n",
                "//\n",
                "//                         BusTub\n",
                "//\n",
                "// count_min_sketch.cpp\n",
                "//\n",
                "// Identification: src/primer/count_min_sketch.cpp\n",
                "//\n",
                "// Copyright (c) 2015-2025, Carnegie Mellon University Database Group\n",
                "//\n",
                "//===----------------------------------------------------------------------===//\n",
                "#include <iostream>\n",
            ),
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        // Source content lines are 2, 4, 6, 8 -> Below places lenses on 3, 5, 7, 9.
        assert_eq!(lens_lines(&lenses), vec![3, 5, 7, 9]);
    }

    #[tokio::test]
    async fn per_line_does_not_panic_when_final_line_exceeds_max_width() {
        let long_cn = "这是一段非常长而且明确超过八十列显示宽度的最后一行翻译结果，用来验证绝对不会越界崩溃。";
        let (_mock, mut cfg, engine) =
            mock_chat_engine(&format!("[\"第一行。\", \"第二行。\", \"{long_cn}\"]")).await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.max_line_width = 80;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;

        let uri = "file:///tmp/long_last_line.cpp";
        let docs = test_doc(
            uri,
            "cpp",
            "// First line.\n// Second line.\n// A very long third line that translates past 80 columns.\nint x = 0;\n",
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lenses.len(), 3);
        assert_eq!(lens_titles(&lenses)[2], long_cn);
    }

    #[tokio::test]
    async fn per_line_handles_crlf_and_six_blank_star_lines_accurately() {
        let (_mock, mut cfg, engine) = mock_chat_engine(
            "[\"草图构造函数。\", \"草图矩阵的宽度。\", \"草图矩阵的深度。\", \"如果宽度或深度为零。\"]",
        )
        .await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;

        let uri = "file:///tmp/crlf_six_blanks.cpp";
        let docs = test_doc(
            uri,
            "cpp",
            concat!(
                "/**\r\n",
                " * Constructor for the count-min sketch.\r\n",
                " *\r\n",
                " *\r\n",
                " *\r\n",
                " *\r\n",
                " *\r\n",
                " *\r\n",
                " * @param width The width of the sketch matrix.\r\n",
                " * @param depth The depth of the sketch matrix.\r\n",
                " * @throws std::invalid_argument if width or depth are zero.\r\n",
                " */\r\n",
                "int main() {}\r\n",
            ),
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        // Content lines: 1, 8, 9, 10 -> Below anchors: 2, 9, 10, 11.
        assert_eq!(lens_lines(&lenses), vec![2, 9, 10, 11]);
    }

    #[tokio::test]
    async fn bare_doxygen_tag_and_decorative_banner_only_emit_no_spurious_lenses() {
        let (_mock, mut cfg, engine) = mock_chat_engine("构造草图").await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;

        let uri = "file:///tmp/bare_doxygen.cpp";
        let docs = test_doc(
            uri,
            "cpp",
            concat!(
                "//===------===//\n",
                "/** @return */\n",
                "/** @brief Construct sketch */\n",
                "int x = 0;\n",
            ),
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lens_lines(&lenses), vec![3]);
        assert_eq!(lens_titles(&lenses), vec!["@brief 构造草图"]);
    }

    #[tokio::test]
    async fn per_line_at_eof_clamps_safely_without_shifting_past_last_line() {
        let (_mock, mut cfg, engine) = mock_chat_engine("[\"第一句。\", \"第二句。\"]").await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;

        let uri = "file:///tmp/eof_comment.cpp";
        let docs = test_doc(uri, "cpp", "// First sentence.\n// Second sentence.");

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        // No trailing line after line 1 -> falls back to Above (lines 0 and 1).
        assert_eq!(lens_lines(&lenses), vec![0, 1]);
    }

    #[test]
    fn non_blank_content_lines_from_snapshot_ignores_leading_bom_blank_line() {
        let bom_uri = "file:///tmp/bom_blank.rs";
        let docs = test_doc(bom_uri, "rust", "\u{FEFF}//   \n// actual text\n");
        let snap = docs.snapshot(bom_uri).expect("snapshot");
        let metas = vec![
            CommentLineMeta {
                line: 0,
                prefix: "//".to_owned(),
                role: CommentLineRole::Content,
            },
            CommentLineMeta {
                line: 1,
                prefix: "//".to_owned(),
                role: CommentLineRole::Content,
            },
        ];
        assert_eq!(
            non_blank_content_lines_from_snapshot(&snap, &metas),
            vec![1],
            "line 0 with leading BOM and empty comment body must be treated as blank"
        );
    }

    #[tokio::test]
    async fn code_lens_emits_cached_entries_when_uncached_comment_is_rate_limited() {
        let (mock, mut cfg, engine) = mock_chat_engine_once("已缓存注释").await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_position = CodeLensPosition::Above;
        let uri = "file:///tmp/partial_lens.rs";

        // First call caches "Cached comment".
        let docs = test_doc(uri, "rust", "// Cached comment\nfn a() {}\n");
        let initial = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(initial.len(), 1);

        // Now return 429 for any new uncached comment and verify cached lens survives.
        mount_chat_429(&mock).await;
        open_test_doc_version(
            &docs,
            uri,
            2,
            "rust",
            "// Cached comment\nfn a() {}\n\n// Uncached comment\nfn b() {}\n",
        );
        let partial = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(
            lens_titles(&partial),
            vec!["已缓存注释"],
            "cached comment lens must survive when uncached comment hits 429"
        );
    }

    #[tokio::test]
    async fn code_lens_respects_off_inlay_modes_and_block_position_below() {
        let (mock, mut cfg, engine) = mock_chat_engine("块级译文").await;
        cfg.browse.code_lens_layout = CodeLensLayout::Block;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        let uri = "file:///tmp/block_below.rs";
        let docs = test_doc(
            uri,
            "rust",
            "// Top comment\nfn a() {}\n// Last line comment",
        );

        for mode in [BrowseMode::Off, BrowseMode::InlayHint] {
            cfg.browse.mode = mode;
            assert_eq!(
                handle_code_lens(
                    &make_params(uri),
                    &docs,
                    &engine,
                    &cfg,
                    CancellationToken::new(),
                )
                .await,
                Vec::new(),
                "code lens must stay empty in {mode:?} mode"
            );
        }

        cfg.browse.mode = BrowseMode::CodeLens;
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert_eq!(
            handle_code_lens(&make_params(uri), &docs, &engine, &cfg, cancelled).await,
            Vec::new(),
            "pre-cancelled token must emit no lenses"
        );
        assert!(
            mock.received_requests().await.expect("requests").is_empty(),
            "suppressed modes and pre-cancelled calls must not hit upstream"
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(
            lens_lines(&lenses),
            vec![1, 2],
            "line-0 anchors to line 1; EOF clamps to last line 2"
        );
    }

    #[tokio::test]
    async fn code_lens_missing_uri_commentless_file_and_upstream_500_return_empty() {
        let (mock, mut cfg, engine) = mock_chat_status(500).await;
        cfg.browse.mode = BrowseMode::CodeLens;
        let docs = DocumentManager::new();

        assert_eq!(
            handle_code_lens(
                &make_params("file:///tmp/missing_lens.rs"),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await,
            Vec::new(),
            "missing document URI must return empty"
        );

        let no_comments = "file:///tmp/no_comments.rs";
        open_test_doc(&docs, no_comments, "rust", "fn main() { let x = 1; }\n");
        assert_eq!(
            handle_code_lens(
                &make_params(no_comments),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await,
            Vec::new(),
            "commentless file must return empty"
        );
        assert_eq!(
            mock.received_requests().await.expect("requests").len(),
            0,
            "missing URI and commentless file must not call upstream"
        );

        let with_comment = "file:///tmp/err_500.rs";
        open_test_doc(
            &docs,
            with_comment,
            "rust",
            "// Trigger upstream error\nfn a() {}\n",
        );
        assert_eq!(
            handle_code_lens(
                &make_params(with_comment),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await,
            Vec::new(),
            "upstream 500 error must degrade gracefully to empty lenses"
        );
    }

    #[tokio::test]
    async fn code_lens_both_browse_mode_emits_lenses() {
        let (_mock, mut cfg, engine) = mock_chat_engine("双模式译文").await;
        cfg.browse.mode = BrowseMode::Both;
        cfg.browse.code_lens_position = CodeLensPosition::Above;
        let uri = "file:///tmp/both_mode.rs";
        let docs = test_doc(uri, "rust", "// Dual mode comment\nfn a() {}\n");

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lens_titles(&lenses), vec!["双模式译文"]);
    }

    #[tokio::test]
    async fn code_lens_per_line_position_above_anchors_directly_on_content_lines() {
        let (_mock, mut cfg, engine) =
            mock_chat_engine("[\"第一段说明。\", \"第二段说明。\"]").await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;
        cfg.browse.code_lens_position = CodeLensPosition::Above;
        let uri = "file:///tmp/perline_above.cpp";
        let docs = test_doc(
            uri,
            "cpp",
            "/**\n * First paragraph.\n *\n * Second paragraph.\n */\nint x = 0;\n",
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(
            lens_lines(&lenses),
            vec![1, 3],
            "PerLine + Above must anchor directly on non-blank content lines without +1 shift"
        );
    }

    #[tokio::test]
    async fn code_lens_per_line_zero_max_line_width_only_splits_on_explicit_newlines() {
        let long_first = "这是一段非常非常长而且明显超过八十列的单行翻译，在无限宽度模式下必须保持在第一行而不进行自动折行。";
        let (_mock, mut cfg, engine) =
            mock_chat_engine(&format!("[\"{long_first}\", \"第二行短译文。\"]")).await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;
        cfg.browse.code_lens_position = CodeLensPosition::Above;
        cfg.browse.max_line_width = 0;

        let uri = "file:///tmp/perline_unlimited.rs";
        let docs = test_doc(
            uri,
            "rust",
            "// First long line.\n// Second short line\n// continues onto third.\nfn demo() {}\n",
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(
            lens_titles(&lenses),
            vec![long_first, "第二行短译文。"],
            "max_line_width=0 must split only on explicit newlines, never by column count"
        );
    }

    #[tokio::test]
    async fn code_lens_command_payload_and_title_formatting_for_block_and_per_line() {
        let (_mock, mut cfg, engine) =
            mock_chat_engine("[\"第一句译文。\", \"第二句译文。\"]").await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_position = CodeLensPosition::Above;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;

        let uri = "file:///tmp/payload.rs";
        let docs = test_doc(
            uri,
            "rust",
            "// First sentence.\n// Second sentence.\nfn demo() {}\n",
        );

        let per_line = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(per_line.len(), 2);
        let expected_orig = "First sentence.\nSecond sentence.";
        let expected_cleaned = "第一句译文。\n第二句译文。";
        for lens in &per_line {
            assert!(lens.data.is_none());
            let cmd = lens.command.as_ref().expect("command");
            assert_eq!(cmd.command, SHOW_TRANSLATION_COMMAND);
            assert_eq!(
                cmd.arguments,
                Some(vec![
                    Value::String(expected_orig.to_owned()),
                    Value::String(expected_cleaned.to_owned()),
                ]),
                "every perLine lens must carry identical [orig, cleaned] payload"
            );
        }

        // Verify Block layout payload and collapsed title with Doxygen tags.
        let (_mock_block, mut block_cfg, block_engine) =
            mock_chat_engine("[\"简要说明。\", \"返回计数。\"]").await;
        block_cfg.browse.mode = BrowseMode::CodeLens;
        block_cfg.browse.code_lens_layout = CodeLensLayout::Block;
        block_cfg.browse.code_lens_position = CodeLensPosition::Above;
        let doxy_uri = "file:///tmp/payload_block.cpp";
        open_test_doc(
            &docs,
            doxy_uri,
            "cpp",
            "/**\n * @brief Short summary.\n * @return Returns count.\n */\nint count();\n",
        );
        let block_lenses = handle_code_lens(
            &make_params(doxy_uri),
            &docs,
            &block_engine,
            &block_cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(block_lenses.len(), 1);
        assert_eq!(block_lenses[0].range.start.line, 0);
        assert_eq!(block_lenses[0].range.end.line, 3);
        let cmd = block_lenses[0].command.as_ref().expect("block command");
        assert_eq!(cmd.command, SHOW_TRANSLATION_COMMAND);
        assert_eq!(cmd.title, "@brief 简要说明。 @return 返回计数。");
        assert_eq!(
            cmd.arguments,
            Some(vec![
                Value::String("@brief Short summary.\n@return Returns count.".to_owned()),
                Value::String("@brief 简要说明。\n@return 返回计数。".to_owned()),
            ])
        );
    }

    #[tokio::test]
    async fn code_lens_skip_if_target_lang_skips_chinese_and_translates_when_disabled() {
        let (mock, mut cfg, engine) = mock_chat_engine("英文注释译文").await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_position = CodeLensPosition::Above;
        cfg.languages.skip_if_target_lang = true;

        let zh_only = "file:///tmp/zh_only_lens.rs";
        let docs = test_doc(
            zh_only,
            "rust",
            "// 这是一条已经使用目标语言编写的中文注释\nfn a() {}\n",
        );
        assert_eq!(
            handle_code_lens(
                &make_params(zh_only),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await,
            Vec::new(),
            "target-language comment must emit no lens when skipIfTargetLang=true"
        );
        assert_eq!(
            mock.received_requests().await.expect("requests").len(),
            0,
            "skipIfTargetLang=true must avoid calling upstream for target-lang comments"
        );

        // Mixed document translates only the English comment.
        let mixed = "file:///tmp/mixed_lang_lens.rs";
        open_test_doc(
            &docs,
            mixed,
            "rust",
            "// 这是中文注释\nfn a() {}\n\n// English comment here\nfn b() {}\n",
        );
        let mixed_lenses = handle_code_lens(
            &make_params(mixed),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lens_lines(&mixed_lenses), vec![3]);

        // Disabling skipIfTargetLang sends target-lang comment upstream.
        cfg.languages.skip_if_target_lang = false;
        let kept_lenses = handle_code_lens(
            &make_params(zh_only),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lens_titles(&kept_lenses), vec!["英文注释译文"]);
    }

    #[tokio::test]
    async fn code_lens_skips_unchanged_echoed_translation() {
        let (_mock, mut cfg, engine) = mock_chat_engine("Unchanged comment").await;
        cfg.browse.mode = BrowseMode::CodeLens;
        let uri = "file:///tmp/echo_lens.rs";
        let docs = test_doc(uri, "rust", "// Unchanged comment\nfn a() {}\n");
        assert_eq!(
            handle_code_lens(
                &make_params(uri),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await,
            Vec::new(),
            "echoed unchanged translation must not emit a duplicate CodeLens"
        );
    }

    #[tokio::test]
    async fn code_lens_partial_429_preserves_slot_alignment_across_multiline_per_line_blocks() {
        let (mock, mut cfg, engine) = mock_chat_engine_once(
            "[\"块一第一行。\", \"块一第二行。\", \"块二第一行。\", \"块三译文。\"]",
        )
        .await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;
        cfg.browse.code_lens_position = CodeLensPosition::Above;
        let uri = "file:///tmp/partial_align.rs";

        // Warm cache for block 1 (2 lines), line 1 of block 2, and block 3 (1 line).
        let docs = test_doc(
            uri,
            "rust",
            concat!(
                "// Block one first.\n// Block one second.\nfn a() {}\n",
                "// Block two first.\nfn b() {}\n",
                "// Block three only.\nfn c() {}\n",
            ),
        );
        let warmed = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(warmed.len(), 4);

        // Return 429 for any uncached text, and add an uncached second line to block 2.
        mount_chat_429(&mock).await;
        open_test_doc_version(
            &docs,
            uri,
            2,
            "rust",
            concat!(
                "// Block one first.\n// Block one second.\nfn a() {}\n",
                "// Block two first.\n// Block two uncached second.\nfn b() {}\n",
                "// Block three only.\nfn c() {}\n",
            ),
        );
        let partial = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(
            lens_titles(&partial),
            vec!["块一第一行。", "块一第二行。", "块三译文。"],
            "partially-failed block 2 must drop cleanly without shifting block 3's slot"
        );
    }

    #[test]
    fn non_blank_content_lines_excludes_delimiters_blank_stars_and_supports_empty_prefix() {
        let uri = "file:///tmp/meta_lines.cpp";
        let docs = test_doc(uri, "cpp", "/**\n * first\n *   \t\nraw line\n   \n */\n");
        let snap = docs.snapshot(uri).expect("snapshot");
        let metas = vec![
            CommentLineMeta {
                line: 0,
                prefix: "/**".to_owned(),
                role: CommentLineRole::DelimiterOnly,
            },
            CommentLineMeta {
                line: 1,
                prefix: "*".to_owned(),
                role: CommentLineRole::Content,
            },
            CommentLineMeta {
                line: 2,
                prefix: "*".to_owned(),
                role: CommentLineRole::Content,
            },
            CommentLineMeta {
                line: 3,
                prefix: String::new(),
                role: CommentLineRole::Content,
            },
            CommentLineMeta {
                line: 4,
                prefix: String::new(),
                role: CommentLineRole::Content,
            },
            CommentLineMeta {
                line: 5,
                prefix: "*/".to_owned(),
                role: CommentLineRole::DelimiterOnly,
            },
        ];
        assert_eq!(
            non_blank_content_lines_from_snapshot(&snap, &metas),
            vec![1, 3],
            "only non-blank Content lines (with or without prefix) should be kept"
        );
    }

    #[tokio::test]
    async fn code_lens_fenced_code_inside_comment_excluded_from_upstream_payload() {
        let (mock, mut cfg, engine) = mock_chat_engine("[\"前置说明。\", \"后置说明。\"]").await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_layout = CodeLensLayout::Block;
        cfg.browse.code_lens_position = CodeLensPosition::Above;
        let uri = "file:///tmp/fence_lens.rs";
        let docs = test_doc(
            uri,
            "rust",
            concat!(
                "/// Before fence.\n",
                "/// ```rust\n",
                "/// let secret_code_token = 42;\n",
                "/// ```\n",
                "/// After fence.\n",
                "fn demo() {}\n",
            ),
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lenses.len(), 1);
        let reqs = mock.received_requests().await.expect("requests");
        assert_eq!(reqs.len(), 1);
        let req_body = String::from_utf8_lossy(&reqs[0].body);
        assert!(
            !req_body.contains("secret_code_token"),
            "fenced code body must not be sent to translation upstream: {req_body}"
        );
        let args = lenses[0]
            .command
            .as_ref()
            .and_then(|c| c.arguments.as_ref())
            .expect("arguments");
        assert_eq!(
            args[1].as_str(),
            Some("前置说明。\n```rust\nlet secret_code_token = 42;\n```\n后置说明。")
        );
    }

    #[tokio::test]
    async fn code_lens_per_line_below_at_eof_shifts_when_wrapped_lines_fit_before_last_line() {
        let (_mock, mut cfg, engine) =
            mock_chat_engine("[\"第一段合并译文。\", \"第二段合并译文。\"]").await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;
        cfg.browse.code_lens_position = CodeLensPosition::Below;

        let uri = "file:///tmp/eof_short_wrap.rs";
        // 4 lines total (0..=3) at EOF, soft-wrapped into 2 logical paragraphs -> wrapped_len=2,
        // last_target = line 1, and 1 + 1 < 4, so Below shifts safely to lines 1 and 2.
        let docs = test_doc(
            uri,
            "rust",
            "// First line continues\n// onto second line.\n// Third line continues\n// onto fourth line.",
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lens_lines(&lenses), vec![1, 2]);
    }

    #[tokio::test]
    async fn code_lens_supports_python_and_typescript_jsdoc_comments() {
        let (_mock, mut cfg, engine) =
            mock_chat_engine("[\"用户名称。\", \"格式化后的问候语。\"]").await;
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;
        cfg.browse.code_lens_position = CodeLensPosition::Above;

        let ts_uri = "file:///tmp/greet.ts";
        let docs = test_doc(
            ts_uri,
            "typescript",
            concat!(
                "/**\n",
                " * @param {string} name User display name.\n",
                " * @returns {string} Formatted greeting.\n",
                " */\n",
                "export function greet(name: string): string { return name; }\n",
            ),
        );

        let ts_lenses = handle_code_lens(
            &make_params(ts_uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(
            lens_titles(&ts_lenses),
            vec![
                "@param {string} name 用户名称。",
                "@returns {string} 格式化后的问候语。"
            ]
        );

        let (_py_mock, mut py_cfg, py_engine) = mock_chat_engine("初始化工作器").await;
        py_cfg.browse.mode = BrowseMode::CodeLens;
        py_cfg.browse.code_lens_position = CodeLensPosition::Above;
        let py_uri = "file:///tmp/worker.py";
        open_test_doc(
            &docs,
            py_uri,
            "python",
            "# Initialize worker\ndef run():\n    pass\n",
        );
        let py_lenses = handle_code_lens(
            &make_params(py_uri),
            &docs,
            &py_engine,
            &py_cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lens_titles(&py_lenses), vec!["初始化工作器"]);
    }
}
