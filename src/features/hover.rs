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
            if texts.is_empty() {
                return None;
            }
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
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::test_support::make_test_engine;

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

    #[tokio::test]
    async fn translates_comment_and_meaningful_string_while_ignoring_code_and_urls() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "连接数据库失败" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        let docs = DocumentManager::new();
        let uri = "file:///tmp/hover.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            concat!(
                "// Failed to connect to database\n",
                "fn connect() {\n",
                "    let msg = \"Failed to connect to database\";\n",
                "    let url = \"https://example.com\";\n",
                "}\n",
            )
            .to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );

        // 1. Ordinary code symbol returns None (never obstructs rust-analyzer).
        let on_code = handle_hover(
            &hover_params(uri, 1, 4),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert!(on_code.is_none());

        // 2. Non-meaningful URL string returns None when filter_trivial_strings is enabled.
        let on_url = handle_hover(
            &hover_params(uri, 3, 18),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert!(on_url.is_none());

        // 3. Meaningful string literal returns translated hover.
        cfg.hover.content_mode = HoverDisplayMode::AppendBelow;
        let on_str = handle_hover(
            &hover_params(uri, 2, 20),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await
        .expect("meaningful string hover");
        match on_str.contents {
            HoverContents::Markup(m) => {
                assert!(m.value.contains("Failed to connect to database"));
                assert!(m.value.contains("连接数据库失败"));
            }
            _ => panic!("expected markdown hover"),
        }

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
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "示例链接" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        let docs = DocumentManager::new();
        let uri = "file:///tmp/trivial.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "let url = \"https://example.com\";\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );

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
        let hover = handle_hover(
            &hover_params(uri, 0, 14),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await
        .expect("unfiltered trivial string should translate");
        match hover.contents {
            HoverContents::Markup(m) => assert_eq!(m.value, "示例链接"),
            _ => panic!("expected markdown hover"),
        }
    }

    #[tokio::test]
    async fn hover_preserves_multiline_doxygen_tags_and_line_breaks() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": {
                        "content": "[\"构造草图\", \"哈希函数数\", \"如果宽度或深度为零。\"]"
                    }
                }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.hover.enabled = true;
        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/hover_doxygen.cpp";
        docs.open(
            uri.to_owned(),
            1,
            "cpp".to_owned(),
            concat!(
                "/** @brief Construct sketch\n",
                " * @param depth Number of hash functions\n",
                " * @throws std::invalid_argument if width or depth are zero.\n",
                " */\n",
            )
            .to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );

        let hovered = handle_hover(
            &hover_params(uri, 1, 6),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await
        .expect("doxygen hover");
        let HoverContents::Markup(mc) = hovered.contents else {
            panic!("expected markup hover");
        };
        assert_eq!(
            mc.value,
            "@brief 构造草图  \n@param depth 哈希函数数  \n@throws std::invalid_argument 如果宽度或深度为零。"
        );
    }

    #[tokio::test]
    async fn hover_preserves_blank_paragraph_breaks_between_comment_paragraphs() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": {
                        "content": "[\"第一段。\", \"第二段。\"]"
                    }
                }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.hover.enabled = true;
        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/hover_para.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// First paragraph.\n//\n// Second paragraph.\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );

        let hovered = handle_hover(
            &hover_params(uri, 0, 5),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await
        .expect("paragraph hover");
        let HoverContents::Markup(mc) = hovered.contents else {
            panic!("expected markup hover");
        };
        assert_eq!(mc.value, "第一段。\n\n第二段。");
    }

    #[tokio::test]
    async fn hover_preserves_multiline_string_literal_breaks_and_at_tokens_verbatim() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": {
                        "content": "[\"第一行。\", \"@throw away 第二行\"]"
                    }
                }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.hover.enabled = true;
        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/hover_multiline_str.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "let msg = \"First line.\r\n@throw away second line\";\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );

        let hovered = handle_hover(
            &hover_params(uri, 0, 14),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await
        .expect("multiline string hover");
        let HoverContents::Markup(mc) = hovered.contents else {
            panic!("expected markup hover");
        };
        assert_eq!(
            mc.value, "第一行。  \n@throw away 第二行",
            "string literal hover must preserve line breaks and keep @throw away verbatim"
        );
    }

    #[tokio::test]
    async fn hover_modes_prepend_replace_disabled_strings_and_provider_error() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "前置译文" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.hover.enabled = true;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/hover_modes.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// Original comment\nlet msg = \"Meaningful error text\";\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );

        cfg.hover.content_mode = HoverDisplayMode::PrependAbove;
        let p = handle_hover(
            &hover_params(uri, 0, 5),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await
        .expect("prepend hover");
        let HoverContents::Markup(mc) = p.contents else {
            panic!("expected markup")
        };
        assert!(mc.value.starts_with("前置译文") && mc.value.ends_with("Original comment"));

        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let r = handle_hover(
            &hover_params(uri, 0, 5),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await
        .expect("replace hover");
        let HoverContents::Markup(rc) = r.contents else {
            panic!("expected markup")
        };
        assert_eq!(rc.value, "前置译文");

        cfg.hover.translate_strings = false;
        assert!(
            handle_hover(
                &hover_params(uri, 1, 14),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new()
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

        mock.reset().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&mock)
            .await;
        docs.open(
            uri.to_owned(),
            2,
            "rust".to_owned(),
            "// Brand new uncached failure comment\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );
        assert!(
            handle_hover(
                &hover_params(uri, 0, 5),
                &docs,
                &engine,
                &cfg,
                CancellationToken::new()
            )
            .await
            .is_none()
        );
    }

    #[tokio::test]
    async fn hover_string_literal_verbatim_lines_preserves_soft_newlines_doxygen_and_fences() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": {
                        "content": "[\"第一软行\", \"第二软行\", \"@param foo 说明\", \"```rust\", \"令 x = 1;\"]"
                    }
                }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.hover.enabled = true;
        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/hover_verbatim_str.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "let msg = \"first soft line\nsecond soft line\n@param foo bar\n```rust\nlet x = 1;\n```\";\n"
                .to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );

        let hovered = handle_hover(
            &hover_params(uri, 0, 14),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await
        .expect("verbatim string hover");
        let HoverContents::Markup(mc) = hovered.contents else {
            panic!("expected markup hover");
        };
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
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "连接超时" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.hover.enabled = true;
        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/hover_utf16.rs";
        // Line 0: `let s = "😀中文"; ` -> 9 + 2 (surrogate pair) + 2 + 3 = 16 UTF-16 units before `//`
        // Line 1: `/* 😀中 */ let m = ` -> 3 + 2 + 1 + 12 = 18 UTF-16 units before `"`
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "let s = \"😀中文\"; // Hello world\n/* 😀中 */ let m = \"Connection timed out\";\n"
                .to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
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
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "[\"第一行。\", \"第二行。\"]" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.hover.enabled = true;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/hover_fence_modes.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "/// First line.\n/// ```rust\n/// let x = 1;\n/// ```\n/// Second line.\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );

        let expected_orig = "First line.  \n```rust\nlet x = 1;\n```\nSecond line.";
        let expected_trans = "第一行。  \n```rust\nlet x = 1;\n```\n第二行。";

        cfg.hover.content_mode = HoverDisplayMode::AppendBelow;
        let append = handle_hover(
            &hover_params(uri, 0, 5),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await
        .expect("append hover");
        let HoverContents::Markup(a_mc) = append.contents else {
            panic!("expected markup");
        };
        assert_eq!(
            a_mc.value,
            format!("{expected_orig}\n\n---\n\n{expected_trans}")
        );

        cfg.hover.content_mode = HoverDisplayMode::PrependAbove;
        let prepend = handle_hover(
            &hover_params(uri, 0, 5),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await
        .expect("prepend hover");
        let HoverContents::Markup(p_mc) = prepend.contents else {
            panic!("expected markup");
        };
        assert_eq!(
            p_mc.value,
            format!("{expected_trans}\n\n---\n\n{expected_orig}")
        );

        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let replace = handle_hover(
            &hover_params(uri, 0, 5),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await
        .expect("replace hover");
        let HoverContents::Markup(r_mc) = replace.contents else {
            panic!("expected markup");
        };
        assert_eq!(r_mc.value, expected_trans);
    }

    #[tokio::test]
    async fn hover_skip_if_target_lang_skips_target_comment_and_translates_when_disabled() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "重新润色后的中文注释" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.hover.enabled = true;
        cfg.hover.content_mode = HoverDisplayMode::Replace;
        cfg.languages.skip_if_target_lang = true;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/hover_zh.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// 这是一条目标语言中文注释\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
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
            "target-lang comment must return None when skipIfTargetLang=true"
        );
        assert_eq!(
            mock.received_requests().await.expect("requests").len(),
            0,
            "skipped target-lang hover must not call upstream"
        );

        cfg.languages.skip_if_target_lang = false;
        let hover = handle_hover(
            &hover_params(uri, 0, 5),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await
        .expect("hover when skipIfTargetLang=false");
        let HoverContents::Markup(mc) = hover.contents else {
            panic!("expected markup");
        };
        assert_eq!(mc.value, "重新润色后的中文注释");
    }

    #[tokio::test]
    async fn hover_returns_none_for_whitespace_string_fence_only_and_bare_doxygen_comments() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "不应返回" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.hover.enabled = true;
        cfg.extract.filter_trivial_strings = false;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/hover_empty_targets.cpp";
        docs.open(
            uri.to_owned(),
            1,
            "cpp".to_owned(),
            concat!(
                "const char* ws = \"   \t  \";\n",
                "/** @return */\n",
                "// ```rust\n",
                "// let x = 1;\n",
                "// ```\n",
            )
            .to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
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
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "Unchanged line" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.hover.enabled = true;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/hover_echo_429.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// Unchanged line\nfn a() {}\n\n// Rate limited comment\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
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

        mock.reset().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "60"))
            .mount(&mock)
            .await;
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
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "不应调用" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.hover.enabled = true;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/hover_cancel.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// Brand new uncached comment\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );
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
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "**注意：**释放资源" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.browse.mode = crate::config::BrowseMode::Off;
        cfg.hover.enabled = true;
        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/hover_browse_off.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "/*\n * **Note:** release resources\n */\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );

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
        let HoverContents::Markup(mc) = hovered.contents else {
            panic!("expected markup");
        };
        assert_eq!(mc.value, "**注意：** 释放资源");
    }

    #[tokio::test]
    async fn hover_merged_line_comments_and_out_of_bounds_cursor() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "合并后的完整注释。" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.hover.enabled = true;
        cfg.hover.content_mode = HoverDisplayMode::Replace;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/hover_merged.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// First part of\n// merged comment\n// block.\n\nfn demo() {}\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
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
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "请求超时" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.hover.enabled = true;
        cfg.hover.translate_comments = false;
        cfg.hover.translate_strings = true;
        cfg.hover.content_mode = HoverDisplayMode::PrependAbove;

        let docs = DocumentManager::new();
        let uri = "file:///tmp/hover_str_only.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// Ignored comment\nlet err = \"Request timed out\";\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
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
        let str_hover = handle_hover(
            &hover_params(uri, 1, 14),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await
        .expect("string hover still active when translate_comments=false");
        let HoverContents::Markup(mc) = str_hover.contents else {
            panic!("expected markup");
        };
        assert_eq!(mc.value, "请求超时\n\n---\n\nRequest timed out");

        // TypeScript JSDoc hover keeps `{string}` type + identifier verbatim.
        let ts_mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "用户标识符。" } }]
            })))
            .mount(&ts_mock)
            .await;
        let (mut ts_cfg, ts_engine) = make_test_engine(format!("{}/v1", ts_mock.uri()));
        ts_cfg.hover.enabled = true;
        ts_cfg.hover.content_mode = HoverDisplayMode::Replace;
        let ts_uri = "file:///tmp/hover_jsdoc.ts";
        docs.open(
            ts_uri.to_owned(),
            1,
            "typescript".to_owned(),
            "/** @param {string} userId User identifier. */\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );
        let ts_hover = handle_hover(
            &hover_params(ts_uri, 0, 8),
            &docs,
            &ts_engine,
            &ts_cfg,
            CancellationToken::new(),
        )
        .await
        .expect("jsdoc hover");
        let HoverContents::Markup(ts_mc) = ts_hover.contents else {
            panic!("expected markup");
        };
        assert_eq!(ts_mc.value, "@param {string} userId 用户标识符。");
    }
}
