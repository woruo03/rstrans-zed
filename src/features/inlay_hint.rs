//! `textDocument/inlayHint` for read-only end-of-line comment contrast.

use std::borrow::Cow;

use lsp_types::{
    InlayHint, InlayHintLabel, InlayHintParams, InlayHintTooltip, MarkupContent, MarkupKind,
    Position,
};
use rstrans_engine::TranslationEngine;
use tokio_util::sync::CancellationToken;

use crate::config::ZedConfig;
use crate::doc::{DocumentManager, to_lsp_pos, to_rstrans_range};
use crate::features::{
    LineSpec, LineSplitMode, collect_block_translation, format_markdown_hard_breaks,
    prepare_comment_block, translate_batch_partial_items, truncate_single_line,
};

/// Batch-translate comments inside the visible `params.range` and return ready-to-render
/// read-only end-of-line inlay hints.
///
/// Zed renders `label` directly from `textDocument/inlayHint`, so visible-range comments are
/// batch-translated here and cached in SQLite/L1 for instant subsequent scrolls.
pub(crate) async fn handle_inlay_hint(
    params: &InlayHintParams,
    docs: &DocumentManager,
    engine: &TranslationEngine,
    config: &ZedConfig,
    cancel: CancellationToken,
) -> Vec<InlayHint> {
    if !config.browse.mode.inlay_hint_enabled() || cancel.is_cancelled() {
        return Vec::new();
    }

    let uri = params.text_document.uri.as_str();
    let Some(snapshot) = docs.snapshot(uri) else {
        return Vec::new();
    };

    let visible = to_rstrans_range(params.range);
    let blocks = snapshot.comments_in_range(visible, 0);

    let mut entries: Vec<(Position, Cow<'_, str>, Vec<LineSpec>)> =
        Vec::with_capacity(blocks.len());
    let mut texts = Vec::with_capacity(blocks.len());
    for block in blocks {
        if !(visible.start..=visible.end).contains(&block.range.end) {
            continue;
        }
        if let Some((orig, specs)) =
            prepare_comment_block(&block.clean_text, LineSplitMode::DoxygenOnly, &mut texts)
        {
            entries.push((to_lsp_pos(block.range.end), orig, specs));
        }
    }
    if texts.is_empty() || cancel.is_cancelled() {
        return Vec::new();
    }

    let Some(partial_items) =
        translate_batch_partial_items(engine, texts, config, cancel, "inlay_hint").await
    else {
        return Vec::new();
    };

    let mut hints = Vec::with_capacity(entries.len());
    let mut item_iter = partial_items.into_iter();
    for (pos, orig, specs) in entries {
        let Some(cleaned) = collect_block_translation(&orig, &specs, &mut item_iter) else {
            continue;
        };
        let summary = truncate_single_line(&cleaned, config.browse.max_line_width);
        hints.push(InlayHint {
            position: pos,
            label: InlayHintLabel::String(summary),
            kind: None,
            text_edits: None,
            tooltip: Some(InlayHintTooltip::MarkupContent(MarkupContent {
                kind: MarkupKind::Markdown,
                value: format_markdown_hard_breaks(&cleaned).into_owned(),
            })),
            padding_left: Some(true),
            padding_right: Some(false),
            data: None,
        });
    }

    hints
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use lsp_types::{Range, TextDocumentIdentifier, Uri, WorkDoneProgressParams};

    use super::*;
    use crate::config::BrowseMode;
    use crate::features::test_helpers::{
        mock_chat_engine, mock_chat_engine_once, mock_chat_status, mount_chat_429, open_test_doc,
        open_test_doc_version, test_doc,
    };

    fn make_hint_params(uri: &str, start: Position, end: Position) -> InlayHintParams {
        InlayHintParams {
            text_document: TextDocumentIdentifier {
                uri: Uri::from_str(uri).expect("uri"),
            },
            range: Range::new(start, end),
            work_done_progress_params: WorkDoneProgressParams::default(),
        }
    }

    fn hint_labels(hints: &[InlayHint]) -> Vec<&str> {
        hints
            .iter()
            .map(|h| match &h.label {
                InlayHintLabel::String(s) => s.as_str(),
                InlayHintLabel::LabelParts(_) => panic!("expected string inlay hint label"),
            })
            .collect()
    }

    fn hint_tooltip_md(hint: &InlayHint) -> &MarkupContent {
        match hint.tooltip.as_ref().expect("tooltip") {
            InlayHintTooltip::MarkupContent(mc) => mc,
            InlayHintTooltip::String(_) => panic!("expected markdown tooltip"),
        }
    }

    #[tokio::test]
    async fn emits_populated_hints_only_when_inlay_mode_enabled_and_within_range() {
        let (_mock, mut cfg, engine) = mock_chat_engine("第一条注释").await;
        let uri = "file:///tmp/hint.rs";
        let docs = test_doc(
            uri,
            "rust",
            "// First comment\nfn a() {}\n\n// Second comment\nfn b() {}\n",
        );
        let params = make_hint_params(uri, Position::new(0, 0), Position::new(1, 0));

        cfg.browse.mode = BrowseMode::CodeLens;
        assert!(
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new())
                .await
                .is_empty(),
            "inlay hints must be suppressed in CodeLens mode"
        );

        cfg.browse.mode = BrowseMode::InlayHint;
        let hints =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(hints.len(), 1, "only visible comment should emit hint");
        assert_eq!(hints[0].position.line, 0);
        assert!(hints[0].text_edits.is_none());
        assert_eq!(hint_labels(&hints), vec!["第一条注释"]);
    }

    #[tokio::test]
    async fn filters_out_multiline_comment_whose_end_exceeds_visible_range() {
        let (_mock, mut cfg, engine) = mock_chat_engine("越界注释").await;
        cfg.browse.mode = BrowseMode::InlayHint;
        let uri = "file:///tmp/hint_oor.rs";
        let docs = test_doc(uri, "rust", "// line 0\n// line 1\n// line 2\nfn a() {}\n");

        // Visible range ends at line 1, while merged comment ends on line 2.
        let params = make_hint_params(uri, Position::new(0, 0), Position::new(1, 0));
        let hints =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert!(
            hints.is_empty(),
            "comment ending outside visible range must not emit out-of-range hint"
        );
    }

    #[tokio::test]
    async fn skips_unchanged_multiline_wrapped_comment_without_echoing() {
        let (_mock, mut cfg, engine) = mock_chat_engine("First line second line").await;
        cfg.browse.mode = BrowseMode::InlayHint;
        let uri = "file:///tmp/echo.rs";
        let docs = test_doc(uri, "rust", "// First line\n// second line\nfn a() {}\n");
        let params = make_hint_params(uri, Position::new(0, 0), Position::new(2, 0));
        let hints =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert!(
            hints.is_empty(),
            "unchanged wrapped comment must not emit duplicate hint"
        );
    }

    #[tokio::test]
    async fn fixes_cjk_markdown_emphasis_in_inlay_hint_tooltip() {
        let (_mock, mut cfg, engine) = mock_chat_engine("**示例：**使用通道").await;
        cfg.browse.mode = BrowseMode::InlayHint;
        let uri = "file:///tmp/bold_hint.rs";
        let docs = test_doc(uri, "rust", "// **Example:** use channel\nfn a() {}\n");
        let params = make_hint_params(uri, Position::new(0, 0), Position::new(1, 0));
        let hints =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(hints.len(), 1);
        assert_eq!(hint_tooltip_md(&hints[0]).value, "**示例：** 使用通道");
    }

    #[tokio::test]
    async fn preserves_doxygen_tags_and_identifiers_in_inlay_hint_and_tooltip() {
        let (_mock, mut cfg, engine) =
            mock_chat_engine("[\"草图矩阵的深度。\", \"如果宽度或深度为零。\"]").await;
        cfg.browse.mode = BrowseMode::InlayHint;
        cfg.browse.max_line_width = 120;

        let uri = "file:///tmp/hint_doxygen.cpp";
        let docs = test_doc(
            uri,
            "cpp",
            "/**\n * @param depth The depth of the sketch matrix.\n * @throws std::invalid_argument if width or depth are zero.\n */\n",
        );
        let params = make_hint_params(uri, Position::new(0, 0), Position::new(4, 0));

        let hints =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(
            hint_labels(&hints),
            vec![
                "@param depth 草图矩阵的深度。 @throws std::invalid_argument 如果宽度或深度为零。"
            ]
        );
        assert_eq!(
            hint_tooltip_md(&hints[0]).value,
            "@param depth 草图矩阵的深度。  \n@throws std::invalid_argument 如果宽度或深度为零。"
        );
    }

    #[tokio::test]
    async fn inlay_hint_emits_cached_entries_when_uncached_comment_is_rate_limited() {
        let (mock, mut cfg, engine) = mock_chat_engine_once("已缓存提示").await;
        cfg.browse.mode = BrowseMode::InlayHint;
        let uri = "file:///tmp/partial_hint.rs";
        let docs = test_doc(uri, "rust", "// Cached hint\nfn a() {}\n");
        let params = make_hint_params(uri, Position::new(0, 0), Position::new(4, 0));
        let initial =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(initial.len(), 1);

        mount_chat_429(&mock).await;
        open_test_doc_version(
            &docs,
            uri,
            2,
            "rust",
            "// Cached hint\nfn a() {}\n\n// Uncached hint\nfn b() {}\n",
        );
        let partial =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(
            hint_labels(&partial),
            vec!["已缓存提示"],
            "cached inlay hint must survive when uncached comment hits 429"
        );
    }

    #[tokio::test]
    async fn pre_cancelled_inlay_hint_returns_empty_without_calling_upstream() {
        let (mock, mut cfg, engine) = mock_chat_engine("不应调用").await;
        cfg.browse.mode = BrowseMode::InlayHint;
        let uri = "file:///tmp/hint_cancelled.rs";
        let docs = test_doc(uri, "rust", "// Comment\nfn a() {}\n");
        let params = make_hint_params(uri, Position::new(0, 0), Position::new(2, 0));
        let cancel = CancellationToken::new();
        cancel.cancel();
        let hints = handle_inlay_hint(&params, &docs, &engine, &cfg, cancel).await;
        assert!(hints.is_empty(), "pre-cancelled token must emit no hints");
        assert!(
            mock.received_requests().await.expect("requests").is_empty(),
            "pre-cancelled inlay hint must not hit upstream"
        );
    }

    #[tokio::test]
    async fn inlay_hint_visible_range_filters_all_four_overlap_cases() {
        let (_mock, mut cfg, engine) =
            mock_chat_engine("[\"跨上边界进入\", \"完全在可见范围内\"]").await;
        cfg.browse.mode = BrowseMode::InlayHint;
        let uri = "file:///tmp/hint_overlap.rs";
        let docs = test_doc(
            uri,
            "rust",
            concat!(
                "// Strictly before\n", // line 0
                "fn a() {}\n",          // line 1
                "// Starts before\n",   // line 2
                "// ends inside\n",     // line 3
                "fn b() {}\n",          // line 4
                "// Fully inside\n",    // line 5
                "fn c() {}\n",          // line 6
                "// Starts inside\n",   // line 7
                "// ends after\n",      // line 8
                "fn d() {}\n",          // line 9
                "// Strictly after\n",  // line 10
            ),
        );

        // Visible range lines 3..=7: includes block ending on line 3 and line 5, excludes lines 0, 7..=8, and 10.
        let params = make_hint_params(uri, Position::new(3, 0), Position::new(7, 100));
        let hints =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(hints.len(), 2);
        assert_eq!(hints[0].position.line, 3);
        assert_eq!(hints[1].position.line, 5);
        assert_eq!(
            hint_labels(&hints),
            vec!["跨上边界进入", "完全在可见范围内"]
        );

        // Inverted range returns empty cleanly.
        let inverted = make_hint_params(uri, Position::new(6, 0), Position::new(3, 0));
        assert!(
            handle_inlay_hint(&inverted, &docs, &engine, &cfg, CancellationToken::new())
                .await
                .is_empty(),
            "inverted visible range must return empty hints"
        );
    }

    #[tokio::test]
    async fn inlay_hint_same_line_column_boundary_filtering() {
        let (_mock, mut cfg, engine) = mock_chat_engine("边界注释").await;
        cfg.browse.mode = BrowseMode::InlayHint;
        let uri = "file:///tmp/hint_col_bound.rs";
        // `// Boundary comment` has length 19 -> ends at (0, 19).
        let docs = test_doc(uri, "rust", "// Boundary comment\n");

        let before_end = make_hint_params(uri, Position::new(0, 0), Position::new(0, 18));
        assert!(
            handle_inlay_hint(&before_end, &docs, &engine, &cfg, CancellationToken::new())
                .await
                .is_empty(),
            "visible range ending before block.range.end column must exclude hint"
        );

        let exact_end = make_hint_params(uri, Position::new(0, 19), Position::new(0, 19));
        let hints =
            handle_inlay_hint(&exact_end, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(
            hints.len(),
            1,
            "inclusive range containing exact block.range.end must emit hint"
        );
        assert_eq!(hints[0].position, Position::new(0, 19));
    }

    #[tokio::test]
    async fn inlay_hint_browse_modes_off_codelens_inlay_and_both() {
        let (mock, mut cfg, engine) = mock_chat_engine("模式测试").await;
        let uri = "file:///tmp/hint_modes.rs";
        let docs = test_doc(uri, "rust", "// Mode test\n");
        let params = make_hint_params(uri, Position::new(0, 0), Position::new(1, 0));

        for disabled in [BrowseMode::Off, BrowseMode::CodeLens] {
            cfg.browse.mode = disabled;
            assert!(
                handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new())
                    .await
                    .is_empty(),
                "inlay hints must stay empty in {disabled:?} mode"
            );
        }
        assert_eq!(
            mock.received_requests().await.expect("requests").len(),
            0,
            "disabled modes must not hit upstream"
        );

        for enabled in [BrowseMode::InlayHint, BrowseMode::Both] {
            cfg.browse.mode = enabled;
            let hints =
                handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
            assert_eq!(hints.len(), 1, "expected hint in {enabled:?} mode");
        }
    }

    #[tokio::test]
    async fn inlay_hint_max_line_width_truncates_label_while_keeping_full_tooltip_and_zero_unlimited()
     {
        let full_cn = "这是一段非常非常长的中文翻译内容用来验证行内提示截断以及无限宽度行为。";
        let (_mock, mut cfg, engine) = mock_chat_engine(full_cn).await;
        cfg.browse.mode = BrowseMode::InlayHint;
        let uri = "file:///tmp/hint_width.rs";
        let docs = test_doc(
            uri,
            "rust",
            "// Very long comment explaining truncation vs unlimited width.\n",
        );
        let params = make_hint_params(uri, Position::new(0, 0), Position::new(1, 0));

        cfg.browse.max_line_width = 12;
        let truncated =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(hint_labels(&truncated), vec!["这是一段非…"]);
        let mc = hint_tooltip_md(&truncated[0]);
        assert_eq!(mc.kind, MarkupKind::Markdown);
        assert_eq!(mc.value, full_cn, "tooltip must keep full untruncated text");

        cfg.browse.max_line_width = 0;
        let unlimited =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(
            hint_labels(&unlimited),
            vec![full_cn],
            "max_line_width=0 must not truncate label"
        );
    }

    #[tokio::test]
    async fn inlay_hint_skip_if_target_lang_skips_chinese_and_translates_when_disabled() {
        let (mock, mut cfg, engine) = mock_chat_engine("译文结果").await;
        cfg.browse.mode = BrowseMode::InlayHint;
        cfg.languages.skip_if_target_lang = true;
        let zh_uri = "file:///tmp/hint_zh.rs";
        let docs = test_doc(zh_uri, "rust", "// 这是一条目标语言的中文注释\n");
        let zh_params = make_hint_params(zh_uri, Position::new(0, 0), Position::new(1, 0));
        assert!(
            handle_inlay_hint(&zh_params, &docs, &engine, &cfg, CancellationToken::new())
                .await
                .is_empty(),
            "target-lang comment must be skipped when skipIfTargetLang=true"
        );
        assert_eq!(
            mock.received_requests().await.expect("requests").len(),
            0,
            "skipIfTargetLang=true must not hit upstream for target-lang comment"
        );

        cfg.languages.skip_if_target_lang = false;
        let hints =
            handle_inlay_hint(&zh_params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(hint_labels(&hints), vec!["译文结果"]);
    }

    #[tokio::test]
    async fn inlay_hint_utf16_end_positions_with_cjk_and_emoji_and_metadata_fields() {
        let (_mock, mut cfg, engine) = mock_chat_engine("[\"英文注释\", \"带表情注释\"]").await;
        cfg.browse.mode = BrowseMode::InlayHint;
        let uri = "file:///tmp/hint_utf16.rs";
        // Line 0: `let x = "😀中文"; // English note` -> 9 + 2 + 2 + 18 = 31 UTF-16 code units.
        // Line 1: `// Note 🚀 end` -> 8 + 2 + 4 = 14 UTF-16 code units.
        let docs = test_doc(
            uri,
            "rust",
            "let x = \"😀中文\"; // English note\n// Note 🚀 end\n",
        );
        let params = make_hint_params(uri, Position::new(0, 0), Position::new(2, 0));
        let hints =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(hints.len(), 2);
        assert_eq!(hints[0].position, Position::new(0, 31));
        assert_eq!(hints[1].position, Position::new(1, 14));
        for hint in &hints {
            assert_eq!(hint.padding_left, Some(true));
            assert_eq!(hint.padding_right, Some(false));
            assert!(hint.kind.is_none());
            assert!(hint.text_edits.is_none());
            assert!(hint.data.is_none());
            assert_eq!(hint_tooltip_md(hint).kind, MarkupKind::Markdown);
        }
    }

    #[tokio::test]
    async fn inlay_hint_missing_uri_commentless_and_non_translatable_comments_return_empty() {
        let (mock, mut cfg, engine) = mock_chat_engine("不应调用").await;
        cfg.browse.mode = BrowseMode::InlayHint;
        let docs = DocumentManager::new();

        let missing = make_hint_params(
            "file:///tmp/missing_hint.rs",
            Position::new(0, 0),
            Position::new(10, 0),
        );
        assert!(
            handle_inlay_hint(&missing, &docs, &engine, &cfg, CancellationToken::new())
                .await
                .is_empty(),
            "missing document URI must return empty hints"
        );

        let empty_uri = "file:///tmp/no_comment_hint.cpp";
        open_test_doc(
            &docs,
            empty_uri,
            "cpp",
            "int x = 1;\n/** @return */\n// ```rust\n// let y = 2;\n// ```\n",
        );
        let empty_params = make_hint_params(empty_uri, Position::new(0, 0), Position::new(10, 0));
        assert!(
            handle_inlay_hint(
                &empty_params,
                &docs,
                &engine,
                &cfg,
                CancellationToken::new()
            )
            .await
            .is_empty(),
            "non-translatable comments must return empty hints"
        );
        assert_eq!(
            mock.received_requests().await.expect("requests").len(),
            0,
            "missing URI and non-translatable comments must not hit upstream"
        );
    }

    #[tokio::test]
    async fn inlay_hint_upstream_500_returns_empty_gracefully() {
        let (_mock, mut cfg, engine) = mock_chat_status(500).await;
        cfg.browse.mode = BrowseMode::InlayHint;
        let uri = "file:///tmp/hint_500.rs";
        let docs = test_doc(uri, "rust", "// Trigger 500 error\n");
        let params = make_hint_params(uri, Position::new(0, 0), Position::new(1, 0));
        assert!(
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new())
                .await
                .is_empty(),
            "upstream 500 error must return empty hints"
        );
    }

    #[tokio::test]
    async fn inlay_hint_partial_429_preserves_slot_alignment_across_multi_slot_doxygen_block() {
        let (mock, mut cfg, engine) =
            mock_chat_engine_once("[\"第一块提示\", \"参数宽度\", \"第三块提示\"]").await;
        cfg.browse.mode = BrowseMode::InlayHint;
        let uri = "file:///tmp/hint_partial_align.cpp";
        let params = make_hint_params(uri, Position::new(0, 0), Position::new(12, 0));

        let docs = test_doc(
            uri,
            "cpp",
            "// First block\nint a = 0;\n/** @param width Matrix width */\nint b = 0;\n// Third block\n",
        );
        let warmed =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(warmed.len(), 3);

        mount_chat_429(&mock).await;
        // Add an uncached second Doxygen line to block 2; block 2 must drop without shifting block 3.
        open_test_doc_version(
            &docs,
            uri,
            2,
            "cpp",
            concat!(
                "// First block\n",
                "int a = 0;\n",
                "/**\n * @param width Matrix width\n * @param depth Uncached depth\n */\n",
                "int b = 0;\n",
                "// Third block\n",
            ),
        );
        let partial =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(
            hint_labels(&partial),
            vec!["第一块提示", "第三块提示"],
            "partially-failed multi-slot Doxygen block must consume all slots without shifting block 3"
        );
    }

    #[tokio::test]
    async fn inlay_hint_fenced_code_in_comment_stays_verbatim_in_tooltip() {
        let (mock, mut cfg, engine) = mock_chat_engine("[\"示例说明。\"]").await;
        cfg.browse.mode = BrowseMode::InlayHint;
        let uri = "file:///tmp/hint_fence.rs";
        let docs = test_doc(
            uri,
            "rust",
            "/// Example usage.\n/// ```rust\n/// let fenced_ident = 1;\n/// ```\nfn demo() {}\n",
        );
        let params = make_hint_params(uri, Position::new(0, 0), Position::new(5, 0));
        let hints =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(hints.len(), 1);
        let reqs = mock.received_requests().await.expect("requests");
        assert_eq!(reqs.len(), 1);
        let body = String::from_utf8_lossy(&reqs[0].body);
        assert!(
            !body.contains("fenced_ident"),
            "fenced code must not be sent to upstream: {body}"
        );
        assert_eq!(
            hint_tooltip_md(&hints[0]).value,
            "示例说明。  \n```rust\nlet fenced_ident = 1;\n```"
        );
    }

    #[tokio::test]
    async fn inlay_hint_block_comment_end_position_and_mixed_lang_skip_alignment() {
        let (_mock, mut cfg, engine) = mock_chat_engine("块注释说明").await;
        cfg.browse.mode = BrowseMode::InlayHint;
        cfg.languages.skip_if_target_lang = true;
        cfg.browse.max_line_width = 3;

        let uri = "file:///tmp/hint_block_mixed.rs";
        let docs = test_doc(
            uri,
            "rust",
            concat!(
                "// 这是一条中文注释\n",
                "fn a() {}\n",
                "/*\n",
                " * Block comment explanation\n",
                " */\n",
            ),
        );
        let params = make_hint_params(uri, Position::new(0, 0), Position::new(5, 0));
        let hints =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(
            hints.len(),
            1,
            "Chinese comment must be skipped while English block comment emits hint"
        );
        assert_eq!(hints[0].position, Position::new(4, 3));
        assert_eq!(
            hint_labels(&hints),
            vec!["块注释…"],
            "max_line_width=3 clamps to 8 cols (3 CJK chars = 6 cols + ellipsis = 7 <= 8)"
        );
    }
}
