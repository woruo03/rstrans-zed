//! `textDocument/hover` handler for comments and meaningful string literals.

use lsp_types::{Hover, HoverContents, HoverParams, MarkupContent, MarkupKind};
use rstrans_engine::TranslationEngine;
use rstrans_extract::is_meaningful_content;
use rstrans_protocol::config::HoverDisplayMode;
use tokio_util::sync::CancellationToken;

use crate::config::ZedConfig;
use crate::doc::{DocumentManager, to_lsp_range, to_rstrans_pos};
use crate::features::{
    LineSplitMode, build_line_specs, collect_block_translation, format_hover_markdown,
    format_markdown_hard_breaks, standard_batch_request, unwrap_comment_soft_newlines,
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
pub async fn handle_hover(
    params: &HoverParams,
    docs: &DocumentManager,
    engine: &TranslationEngine,
    config: &ZedConfig,
    cancel: CancellationToken,
) -> Option<Hover> {
    if !config.hover.enabled {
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

    if source_text.trim().is_empty() {
        return None;
    }

    let (normalized, split_mode) = match target {
        HoverTarget::Comment => (
            unwrap_comment_soft_newlines(source_text),
            LineSplitMode::PerLine,
        ),
        HoverTarget::StringLiteral => (
            std::borrow::Cow::Borrowed(source_text),
            LineSplitMode::VerbatimLines,
        ),
    };
    let mut texts = Vec::new();
    let specs = build_line_specs(&normalized, split_mode, &mut texts);
    if texts.is_empty() {
        return None;
    }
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

    fn make_engine(base_url: String) -> (TranslationEngine, ZedConfig) {
        let (cfg, engine) = make_test_engine(base_url);
        (engine, cfg)
    }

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

        let (engine, mut cfg) = make_engine(format!("{}/v1", mock.uri()));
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

        let (engine, mut cfg) = make_engine(format!("{}/v1", mock.uri()));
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

        let (engine, mut cfg) = make_engine(format!("{}/v1", mock.uri()));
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

        let (engine, mut cfg) = make_engine(format!("{}/v1", mock.uri()));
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

        let (engine, mut cfg) = make_engine(format!("{}/v1", mock.uri()));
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

        let (engine, mut cfg) = make_engine(format!("{}/v1", mock.uri()));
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
}
