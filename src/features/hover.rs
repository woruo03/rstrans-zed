//! `textDocument/hover` handler for comments and meaningful string literals.

use std::borrow::Cow;

use lsp_types::{Hover, HoverContents, HoverParams, MarkupContent, MarkupKind};
use rstrans_engine::TranslationEngine;
use rstrans_extract::is_meaningful_content;
use rstrans_protocol::config::HoverDisplayMode;
use tokio_util::sync::CancellationToken;

use crate::config::ZedConfig;
use crate::doc::{DocumentManager, to_lsp_range, to_rstrans_pos};
use crate::features::{
    LineSplitMode, build_line_specs, collect_block_translation, format_hover_markdown,
    format_markdown_hard_breaks, prepare_comment_block, standard_batch_request,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum HoverTarget {
    Comment,
    StringLiteral,
}

/// Translate the comment block or meaningful string literal at the hover position.
///
/// Returns `None` on ordinary code symbols so native language servers (`rust-analyzer`,
/// `clangd`, `gopls`) remain completely unobstructed.
pub(crate) async fn handle_hover(
    params: &HoverParams,
    docs: &DocumentManager,
    engine: &TranslationEngine,
    config: &ZedConfig,
    cancel: CancellationToken,
) -> Option<Hover> {
    if !config.hover.enabled || cancel.is_cancelled() {
        return None;
    }

    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .as_str();
    let pos = to_rstrans_pos(params.text_document_position_params.position);
    let snapshot = docs.snapshot(uri)?;

    let (source_text, span_range, target) = if config.hover.translate_comments
        && let Some(comment) = snapshot.comment_at(pos)
    {
        (
            comment.clean_text.as_str(),
            comment.range,
            HoverTarget::Comment,
        )
    } else if config.hover.translate_strings
        && let Some(string_span) = snapshot.string_at(pos)
        && (!config.extract.filter_trivial_strings || is_meaningful_content(&string_span.content))
    {
        (
            string_span.content.as_str(),
            string_span.range,
            HoverTarget::StringLiteral,
        )
    } else {
        return None;
    };

    let mut texts = Vec::new();
    let (normalized, specs) = match target {
        HoverTarget::Comment => {
            prepare_comment_block(source_text, LineSplitMode::PerLine, &mut texts)?
        }
        HoverTarget::StringLiteral => {
            if source_text.trim().is_empty() {
                return None;
            }
            let specs = build_line_specs(source_text, LineSplitMode::VerbatimLines, &mut texts);
            (Cow::Borrowed(source_text), specs)
        }
    };
    let req = standard_batch_request(texts, config);
    let batch = match engine.translate_batch(req, cancel).await {
        Ok(batch) => batch,
        Err(err) => {
            tracing::debug!(error = %err, "hover translation skipped/failed");
            return None;
        }
    };
    let mut item_iter = batch.items.into_iter().map(Some);
    let cleaned_translation = collect_block_translation(&normalized, &specs, &mut item_iter)?;
    let trans_md = format_markdown_hard_breaks(&cleaned_translation);
    let body = if config.hover.content_mode == HoverDisplayMode::Replace {
        trans_md.into_owned()
    } else {
        let orig_md = format_markdown_hard_breaks(source_text);
        format_hover_markdown(&orig_md, trans_md, config.hover.content_mode)
    };
    Some(Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value: body,
        }),
        range: Some(to_lsp_range(span_range)),
    })
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use lsp_types::{Position, TextDocumentIdentifier, TextDocumentPositionParams, Uri};
    use rstrans_protocol::config::HoverDisplayMode;

    use super::*;
    use crate::features::test_helpers::{
        mock_chat_engine, mount_chat_429, mount_chat_status, open_test_doc, open_test_doc_version,
        test_doc,
    };

    fn hover_params(uri: &str, line: u32, character: u32) -> HoverParams {
        HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: Uri::from_str(uri).expect("uri"),
                },
                position: Position::new(line, character),
            },
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
        }
    }

    fn hover_markdown(hover: Hover) -> MarkupContent {
        match hover.contents {
            HoverContents::Markup(mc) => mc,
            _ => panic!("expected markdown hover"),
        }
    }

    #[tokio::test]
    async fn translates_comment_and_meaningful_string_while_ignoring_code_and_urls() {
        let (_mock, mut cfg, engine) = mock_chat_engine("连接数据库失败").await;
        let uri = "file:///tmp/hover.rs";
        let docs = test_doc(
            uri,
            "rust",
            concat!(
                "// Failed to connect to database\n",
                "fn connect() {\n",
                "    let msg = \"Failed to connect to database\";\n",
                "    let url = \"https://example.com\";\n",
                "}\n",
            ),
        );

        // 1. Ordinary code symbol returns None (never obstructs rust-analyzer).
        assert!(
            handle_hover(
                &hover_params(uri, 1, 4),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .is_none()
        );

        // 2. Non-meaningful URL string returns None when filter_trivial_strings is enabled.
        assert!(
            handle_hover(
                &hover_params(uri, 3, 18),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .is_none()
        );

        // 3. Meaningful string literal returns translated hover.
        cfg.hover.content_mode = HoverDisplayMode::AppendBelow;
        let on_str = hover_markdown(
            handle_hover(
                &hover_params(uri, 2, 20),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .expect("meaningful string hover"),
        );
        assert!(on_str.value.contains("Failed to connect to database"));
        assert!(on_str.value.contains("连接数据库失败"));

        // 4. Respects translate_comments = false and hover.enabled = false.
        cfg.hover.translate_comments = false;
        assert!(
            handle_hover(
                &hover_params(uri, 0, 5),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .is_none()
        );

        cfg.hover.translate_comments = true;
        cfg.hover.enabled = false;
        assert!(
            handle_hover(
                &hover_params(uri, 0, 5),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .is_none()
        );

        // 5. Pre-cancelled token returns None cleanly.
        cfg.hover.enabled = true;
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(
            handle_hover(&hover_params(uri, 0, 5), &docs, &engine, &cfg, cancelled)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn translates_trivial_string_when_filter_trivial_strings_disabled() {
        let (_mock, mut cfg, engine) = mock_chat_engine("示例链接").await;
        let uri = "file:///tmp/trivial.rs";
        let docs = test_doc(uri, "rust", "let url = \"https://example.com\";\n");

        assert!(
            handle_hover(
                &hover_params(uri, 0, 14),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .is_none()
        );

        cfg.extract.filter_trivial_strings = false;
        let hover = hover_markdown(
            handle_hover(
                &hover_params(uri, 0, 14),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .expect("unfiltered trivial string should translate"),
        );
        assert_eq!(hover.value, "示例链接");
    }

    #[tokio::test]
    async fn hover_preserves_multiline_doxygen_tags_and_line_breaks() {
        let (_mock, mut cfg, engine) =
            mock_chat_engine("[\"构造草图\", \"哈希函数数\", \"如果宽度或深度为零。\"]").await;
        cfg.hover.enabled = true;
        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let uri = "file:///tmp/hover_doxygen.cpp";
        let docs = test_doc(
            uri,
            "cpp",
            concat!(
                "/** @brief Construct sketch\n",
                " * @param depth Number of hash functions\n",
                " * @throws std::invalid_argument if width or depth are zero.\n",
                " */\n",
            ),
        );

        let mc = hover_markdown(
            handle_hover(
                &hover_params(uri, 1, 6),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .expect("doxygen hover"),
        );
        assert_eq!(
            mc.value,
            "@brief 构造草图  \n@param depth 哈希函数数  \n@throws std::invalid_argument 如果宽度或深度为零。"
        );
    }

    #[tokio::test]
    async fn hover_preserves_blank_paragraph_breaks_between_comment_paragraphs() {
        let (_mock, mut cfg, engine) = mock_chat_engine("[\"第一段。\", \"第二段。\"]").await;
        cfg.hover.enabled = true;
        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let uri = "file:///tmp/hover_para.rs";
        let docs = test_doc(
            uri,
            "rust",
            "// First paragraph.\n//\n// Second paragraph.\n",
        );

        let mc = hover_markdown(
            handle_hover(
                &hover_params(uri, 0, 5),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .expect("paragraph hover"),
        );
        assert_eq!(mc.value, "第一段。\n\n第二段。");
    }

    #[tokio::test]
    async fn hover_preserves_multiline_string_literal_breaks_and_at_tokens_verbatim() {
        let (_mock, mut cfg, engine) =
            mock_chat_engine("[\"第一行。\", \"@throw away 第二行\"]").await;
        cfg.hover.enabled = true;
        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let uri = "file:///tmp/hover_multiline_str.rs";
        let docs = test_doc(
            uri,
            "rust",
            "let msg = \"First line.\r\n@throw away second line\";\n",
        );

        let mc = hover_markdown(
            handle_hover(
                &hover_params(uri, 0, 14),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .expect("multiline string hover"),
        );
        assert_eq!(
            mc.value, "第一行。  \n@throw away 第二行",
            "string literal hover must preserve line breaks and keep @throw away verbatim"
        );
    }

    #[tokio::test]
    async fn hover_modes_prepend_replace_disabled_strings_and_provider_error() {
        let (mock, mut cfg, engine) = mock_chat_engine("前置译文").await;
        cfg.hover.enabled = true;
        let uri = "file:///tmp/hover_modes.rs";
        let docs = test_doc(
            uri,
            "rust",
            "// Original comment\nlet msg = \"Meaningful error text\";\n",
        );

        cfg.hover.content_mode = HoverDisplayMode::PrependAbove;
        let mc = hover_markdown(
            handle_hover(
                &hover_params(uri, 0, 5),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .expect("prepend hover"),
        );
        assert!(mc.value.starts_with("前置译文") && mc.value.ends_with("Original comment"));

        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let rc = hover_markdown(
            handle_hover(
                &hover_params(uri, 0, 5),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .expect("replace hover"),
        );
        assert_eq!(rc.value, "前置译文");

        cfg.hover.translate_strings = false;
        assert!(
            handle_hover(
                &hover_params(uri, 1, 14),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .is_none()
        );
        assert!(
            handle_hover(
                &hover_params("file:///tmp/unopened.rs", 0, 0),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .is_none()
        );

        mount_chat_status(&mock, 500).await;
        open_test_doc_version(
            &docs,
            uri,
            2,
            "rust",
            "// Brand new uncached failure comment\n",
        );
        assert!(
            handle_hover(
                &hover_params(uri, 0, 5),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .is_none()
        );
    }

    #[tokio::test]
    async fn hover_string_literal_verbatim_lines_preserves_soft_newlines_doxygen_and_fences() {
        let (mock, mut cfg, engine) = mock_chat_engine(
            "[\"第一软行\", \"第二软行\", \"@param foo 说明\", \"```rust\", \"令 x = 1;\"]",
        )
        .await;
        cfg.hover.enabled = true;
        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let uri = "file:///tmp/hover_verbatim_str.rs";
        let docs = test_doc(
            uri,
            "rust",
            "let msg = \"first soft line\nsecond soft line\n@param foo bar\n```rust\nlet x = 1;\n```\";\n",
        );

        let mc = hover_markdown(
            handle_hover(
                &hover_params(uri, 0, 14),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .expect("verbatim string hover"),
        );
        assert_eq!(mc.kind, MarkupKind::Markdown);
        assert_eq!(
            mc.value,
            "第一软行  \n第二软行  \n@param foo 说明  \n```rust\n令 x = 1;\n```"
        );

        let reqs = mock.received_requests().await.expect("requests");
        assert_eq!(reqs.len(), 1);
        let body = String::from_utf8_lossy(&reqs[0].body);
        assert!(
            body.contains("@param foo bar") && body.contains("let x = 1;"),
            "VerbatimLines must send literal @param and fenced text without stripping: {body}"
        );
    }

    #[tokio::test]
    async fn hover_utf16_cursor_position_on_emoji_and_cjk_lines() {
        let (_mock, mut cfg, engine) = mock_chat_engine("连接超时").await;
        cfg.hover.enabled = true;
        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let uri = "file:///tmp/hover_utf16.rs";
        // Line 0: `let s = "😀中文"; ` -> 9 + 2 (surrogate pair) + 2 + 3 = 16 UTF-16 units before `//`
        // Line 1: `/* 😀中 */ let m = ` -> 3 + 2 + 1 + 12 = 18 UTF-16 units before `"`
        let docs = test_doc(
            uri,
            "rust",
            "let s = \"😀中文\"; // Hello world\n/* 😀中 */ let m = \"Connection timed out\";\n",
        );

        // Col 15 is the space just before `//` -> must return None.
        assert!(
            handle_hover(
                &hover_params(uri, 0, 15),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .is_none(),
            "cursor just before comment at UTF-16 col 15 must return None"
        );

        // Col 16 is the start of `// Hello world` (length 14 -> ends at UTF-16 col 30).
        let on_comment = handle_hover(
            &hover_params(uri, 0, 16),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await
        .expect("hover at UTF-16 col 16 inside comment");
        assert_eq!(
            on_comment.range,
            Some(lsp_types::Range::new(
                Position::new(0, 16),
                Position::new(0, 30),
            ))
        );

        // On line 1, col 17 is space before string literal, col 19 is inside string literal.
        assert!(
            handle_hover(
                &hover_params(uri, 1, 17),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .is_none(),
            "cursor before string at UTF-16 col 17 must return None"
        );
        let on_string = handle_hover(
            &hover_params(uri, 1, 19),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await
        .expect("hover at UTF-16 col 19 inside string");
        assert_eq!(
            on_string.range,
            Some(lsp_types::Range::new(
                Position::new(1, 18),
                Position::new(1, 40),
            ))
        );
    }

    #[tokio::test]
    async fn hover_display_modes_format_multiline_comments_with_hard_breaks_and_fences() {
        let (_mock, mut cfg, engine) = mock_chat_engine("[\"第一行。\", \"第二行。\"]").await;
        cfg.hover.enabled = true;
        let uri = "file:///tmp/hover_fence_modes.rs";
        let docs = test_doc(
            uri,
            "rust",
            "/// First line.\n/// ```rust\n/// let x = 1;\n/// ```\n/// Second line.\n",
        );

        let expected_orig = "First line.  \n```rust\nlet x = 1;\n```\nSecond line.";
        let expected_trans = "第一行。  \n```rust\nlet x = 1;\n```\n第二行。";

        cfg.hover.content_mode = HoverDisplayMode::AppendBelow;
        let a_mc = hover_markdown(
            handle_hover(
                &hover_params(uri, 0, 5),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .expect("append hover"),
        );
        assert_eq!(
            a_mc.value,
            format!("{expected_orig}\n\n---\n\n{expected_trans}")
        );

        cfg.hover.content_mode = HoverDisplayMode::PrependAbove;
        let p_mc = hover_markdown(
            handle_hover(
                &hover_params(uri, 0, 5),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .expect("prepend hover"),
        );
        assert_eq!(
            p_mc.value,
            format!("{expected_trans}\n\n---\n\n{expected_orig}")
        );

        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let r_mc = hover_markdown(
            handle_hover(
                &hover_params(uri, 0, 5),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .expect("replace hover"),
        );
        assert_eq!(r_mc.value, expected_trans);
    }

    #[tokio::test]
    async fn hover_skip_if_target_lang_skips_target_comment_and_translates_when_disabled() {
        let (mock, mut cfg, engine) = mock_chat_engine("重新润色后的中文注释").await;
        cfg.hover.enabled = true;
        cfg.hover.content_mode = HoverDisplayMode::Replace;
        cfg.languages.skip_if_target_lang = true;
        let uri = "file:///tmp/hover_zh.rs";
        let docs = test_doc(uri, "rust", "// 这是一条目标语言中文注释\n");

        assert!(
            handle_hover(
                &hover_params(uri, 0, 5),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .is_none(),
            "target-lang comment must return None when skipIfTargetLang=true"
        );
        assert_eq!(
            mock.received_requests().await.expect("requests").len(),
            0,
            "skipped target-lang hover must not call upstream"
        );

        cfg.languages.skip_if_target_lang = false;
        let mc = hover_markdown(
            handle_hover(
                &hover_params(uri, 0, 5),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .expect("hover when skipIfTargetLang=false"),
        );
        assert_eq!(mc.value, "重新润色后的中文注释");
    }

    #[tokio::test]
    async fn hover_returns_none_for_whitespace_string_fence_only_and_bare_doxygen_comments() {
        let (mock, mut cfg, engine) = mock_chat_engine("不应返回").await;
        cfg.hover.enabled = true;
        cfg.extract.filter_trivial_strings = false;
        let uri = "file:///tmp/hover_empty_targets.cpp";
        let docs = test_doc(
            uri,
            "cpp",
            concat!(
                "const char* ws = \"   \t  \";\n",
                "/** @return */\n",
                "// ```rust\n",
                "// let x = 1;\n",
                "// ```\n",
            ),
        );

        for (line, col) in [(0, 19), (1, 5), (2, 5)] {
            assert!(
                handle_hover(
                    &hover_params(uri, line, col),
                    &docs,
                    &engine,
                    &cfg,
                    CancellationToken::new(),
                )
                .await
                .is_none(),
                "non-translatable target at ({line}, {col}) must return None"
            );
        }
        assert_eq!(
            mock.received_requests().await.expect("requests").len(),
            0,
            "empty/fence-only/bare-doxygen hover must not call upstream"
        );
    }

    #[tokio::test]
    async fn hover_returns_none_when_upstream_echoes_original_or_returns_429() {
        let (mock, mut cfg, engine) = mock_chat_engine("Unchanged line").await;
        cfg.hover.enabled = true;
        let uri = "file:///tmp/hover_echo_429.rs";
        let docs = test_doc(
            uri,
            "rust",
            "// Unchanged line\nfn a() {}\n\n// Rate limited comment\n",
        );

        assert!(
            handle_hover(
                &hover_params(uri, 0, 5),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .is_none(),
            "echoed original text must return None"
        );

        mount_chat_429(&mock).await;
        assert!(
            handle_hover(
                &hover_params(uri, 3, 5),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .is_none(),
            "upstream 429 rate-limit must degrade gracefully to None"
        );
    }

    #[tokio::test]
    async fn hover_pre_cancelled_token_makes_zero_upstream_requests() {
        let (mock, mut cfg, engine) = mock_chat_engine("不应调用").await;
        cfg.hover.enabled = true;
        let uri = "file:///tmp/hover_cancel.rs";
        let docs = test_doc(uri, "rust", "// Brand new uncached comment\n");
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(
            handle_hover(&hover_params(uri, 0, 5), &docs, &engine, &cfg, cancel)
                .await
                .is_none()
        );
        assert_eq!(
            mock.received_requests().await.expect("requests").len(),
            0,
            "pre-cancelled hover must not hit upstream"
        );
    }

    #[tokio::test]
    async fn hover_works_when_browse_mode_is_off_and_fixes_cjk_emphasis() {
        let (_mock, mut cfg, engine) = mock_chat_engine("**注意：**释放资源").await;
        cfg.browse.mode = crate::config::BrowseMode::Off;
        cfg.hover.enabled = true;
        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let uri = "file:///tmp/hover_browse_off.rs";
        let docs = test_doc(uri, "rust", "/*\n * **Note:** release resources\n */\n");

        let hovered = handle_hover(
            &hover_params(uri, 1, 6),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await
        .expect("hover must still work when browse.mode == Off");
        assert_eq!(
            hovered.range,
            Some(lsp_types::Range::new(
                Position::new(0, 0),
                Position::new(2, 3),
            ))
        );
        assert_eq!(hover_markdown(hovered).value, "**注意：** 释放资源");
    }

    #[tokio::test]
    async fn hover_merged_line_comments_and_out_of_bounds_cursor() {
        let (_mock, mut cfg, engine) = mock_chat_engine("合并后的完整注释。").await;
        cfg.hover.enabled = true;
        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let uri = "file:///tmp/hover_merged.rs";
        let docs = test_doc(
            uri,
            "rust",
            "// First part of\n// merged comment\n// block.\n\nfn demo() {}\n",
        );

        let expected_range = Some(lsp_types::Range::new(
            Position::new(0, 0),
            Position::new(2, 9),
        ));
        for line in 0..=2 {
            let hovered = handle_hover(
                &hover_params(uri, line, 4),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .expect("hover on merged line comment");
            assert_eq!(hovered.range, expected_range);
        }

        // Blank line, past-EOL column, and past-EOF line all return None.
        for (line, col) in [(3, 0), (2, 50), (99, 0)] {
            assert!(
                handle_hover(
                    &hover_params(uri, line, col),
                    &docs,
                    &engine,
                    &cfg,
                    CancellationToken::new(),
                )
                .await
                .is_none(),
                "cursor outside comment at ({line}, {col}) must return None"
            );
        }
    }

    #[tokio::test]
    async fn hover_translates_strings_when_comments_disabled_and_handles_typescript_jsdoc() {
        let (_mock, mut cfg, engine) = mock_chat_engine("请求超时").await;
        cfg.hover.enabled = true;
        cfg.hover.translate_comments = false;
        cfg.hover.translate_strings = true;
        cfg.hover.content_mode = HoverDisplayMode::PrependAbove;

        let uri = "file:///tmp/hover_str_only.rs";
        let docs = test_doc(
            uri,
            "rust",
            "// Ignored comment\nlet err = \"Request timed out\";\n",
        );

        assert!(
            handle_hover(
                &hover_params(uri, 0, 5),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .is_none(),
            "comment hover must be suppressed when translate_comments=false"
        );
        let mc = hover_markdown(
            handle_hover(
                &hover_params(uri, 1, 14),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new(),
            )
            .await
            .expect("string hover still active when translate_comments=false"),
        );
        assert_eq!(mc.value, "请求超时\n\n---\n\nRequest timed out");

        // TypeScript JSDoc hover keeps `{string}` type + identifier verbatim.
        let (_ts_mock, mut ts_cfg, ts_engine) = mock_chat_engine("用户标识符。").await;
        ts_cfg.hover.enabled = true;
        ts_cfg.hover.content_mode = HoverDisplayMode::Replace;
        let ts_uri = "file:///tmp/hover_jsdoc.ts";
        open_test_doc(
            &docs,
            ts_uri,
            "typescript",
            "/** @param {string} userId User identifier. */\n",
        );
        let ts_mc = hover_markdown(
            handle_hover(
                &hover_params(ts_uri, 0, 8),
                &docs,
                &ts_engine,
                &ts_cfg,
                CancellationToken::new(),
            )
            .await
            .expect("jsdoc hover"),
        );
        assert_eq!(ts_mc.value, "@param {string} userId 用户标识符。");
    }
}
