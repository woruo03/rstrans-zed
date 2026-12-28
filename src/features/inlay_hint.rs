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
    use super::*;
    use crate::config::BrowseMode;
    use crate::test_support::make_test_engine;
    use lsp_types::{Range, TextDocumentIdentifier, Uri, WorkDoneProgressParams};
    use std::str::FromStr;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn emits_populated_hints_only_when_inlay_mode_enabled_and_within_range() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{ "message": { "content": "第一条注释" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        let docs = DocumentManager::new();
        let uri = "file:///tmp/hint.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// First comment\nfn a() {}\n\n// Second comment\nfn b() {}\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );

        let params = InlayHintParams {
            text_document: TextDocumentIdentifier {
                uri: Uri::from_str(uri).expect("uri"),
            },
            range: Range::new(Position::new(0, 0), Position::new(1, 0)),
            work_done_progress_params: WorkDoneProgressParams::default(),
        };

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
        match &hints[0].label {
            InlayHintLabel::String(s) => assert_eq!(s, "第一条注释"),
            InlayHintLabel::LabelParts(_) => panic!("expected string inlay hint label"),
        }
    }

    #[tokio::test]
    async fn filters_out_multiline_comment_whose_end_exceeds_visible_range() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{ "message": { "content": "越界注释" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.browse.mode = BrowseMode::InlayHint;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/hint_oor.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// line 0\n// line 1\n// line 2\nfn a() {}\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );

        // Visible range ends at line 1, while merged comment ends on line 2.
        let params = InlayHintParams {
            text_document: TextDocumentIdentifier {
                uri: Uri::from_str(uri).expect("uri"),
            },
            range: Range::new(Position::new(0, 0), Position::new(1, 0)),
            work_done_progress_params: WorkDoneProgressParams::default(),
        };
        let hints =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert!(
            hints.is_empty(),
            "comment ending outside visible range must not emit out-of-range hint"
        );
    }

    #[tokio::test]
    async fn skips_unchanged_multiline_wrapped_comment_without_echoing() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{ "message": { "content": "First line second line" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.browse.mode = BrowseMode::InlayHint;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/echo.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// First line\n// second line\nfn a() {}\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );
        let params = InlayHintParams {
            text_document: TextDocumentIdentifier {
                uri: Uri::from_str(uri).expect("uri"),
            },
            range: Range::new(Position::new(0, 0), Position::new(2, 0)),
            work_done_progress_params: WorkDoneProgressParams::default(),
        };
        let hints =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert!(
            hints.is_empty(),
            "unchanged wrapped comment must not emit duplicate hint"
        );
    }

    #[tokio::test]
    async fn fixes_cjk_markdown_emphasis_in_inlay_hint_tooltip() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{ "message": { "content": "**示例：**使用通道" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.browse.mode = BrowseMode::InlayHint;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/bold_hint.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// **Example:** use channel\nfn a() {}\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );
        let params = InlayHintParams {
            text_document: TextDocumentIdentifier {
                uri: Uri::from_str(uri).expect("uri"),
            },
            range: Range::new(Position::new(0, 0), Position::new(1, 0)),
            work_done_progress_params: WorkDoneProgressParams::default(),
        };
        let hints =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(hints.len(), 1);
        match hints[0].tooltip.as_ref().expect("tooltip") {
            InlayHintTooltip::MarkupContent(mc) => assert_eq!(mc.value, "**示例：** 使用通道"),
            InlayHintTooltip::String(_) => panic!("expected markdown tooltip"),
        }
    }

    #[tokio::test]
    async fn preserves_doxygen_tags_and_identifiers_in_inlay_hint_and_tooltip() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": {
                        "content": "[\"草图矩阵的深度。\", \"如果宽度或深度为零。\"]"
                    }
                }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.browse.mode = BrowseMode::InlayHint;
        cfg.browse.max_line_width = 120;

        let docs = DocumentManager::new();
        let uri = "file:///tmp/hint_doxygen.cpp";
        docs.open(
            uri.to_owned(),
            1,
            "cpp".to_owned(),
            "/**\n * @param depth The depth of the sketch matrix.\n * @throws std::invalid_argument if width or depth are zero.\n */\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );

        let params = InlayHintParams {
            text_document: TextDocumentIdentifier {
                uri: Uri::from_str(uri).expect("uri"),
            },
            range: Range::new(Position::new(0, 0), Position::new(4, 0)),
            work_done_progress_params: WorkDoneProgressParams::default(),
        };

        let hints =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(hints.len(), 1);
        match &hints[0].label {
            InlayHintLabel::String(s) => assert_eq!(
                s,
                "@param depth 草图矩阵的深度。 @throws std::invalid_argument 如果宽度或深度为零。"
            ),
            InlayHintLabel::LabelParts(_) => panic!("expected string label"),
        }
        match hints[0].tooltip.as_ref().expect("tooltip") {
            InlayHintTooltip::MarkupContent(mc) => assert_eq!(
                mc.value,
                "@param depth 草图矩阵的深度。  \n@throws std::invalid_argument 如果宽度或深度为零。"
            ),
            InlayHintTooltip::String(_) => panic!("expected markdown tooltip"),
        }
    }

    #[tokio::test]
    async fn inlay_hint_emits_cached_entries_when_uncached_comment_is_rate_limited() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{ "message": { "content": "已缓存提示" } }]
            })))
            .expect(1)
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.browse.mode = BrowseMode::InlayHint;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/partial_hint.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// Cached hint\nfn a() {}\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );
        let params = InlayHintParams {
            text_document: TextDocumentIdentifier {
                uri: Uri::from_str(uri).expect("uri"),
            },
            range: Range::new(Position::new(0, 0), Position::new(4, 0)),
            work_done_progress_params: WorkDoneProgressParams::default(),
        };
        let initial =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(initial.len(), 1);

        mock.reset().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "60"))
            .mount(&mock)
            .await;

        docs.open(
            uri.to_owned(),
            2,
            "rust".to_owned(),
            "// Cached hint\nfn a() {}\n\n// Uncached hint\nfn b() {}\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );
        let partial =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(
            partial.len(),
            1,
            "cached inlay hint must survive when uncached comment hits 429"
        );
        match &partial[0].label {
            InlayHintLabel::String(s) => assert_eq!(s, "已缓存提示"),
            InlayHintLabel::LabelParts(_) => panic!("expected string inlay hint label"),
        }
    }

    #[tokio::test]
    async fn pre_cancelled_inlay_hint_returns_empty_without_calling_upstream() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{ "message": { "content": "不应调用" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.browse.mode = BrowseMode::InlayHint;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/hint_cancelled.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// Comment\nfn a() {}\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );
        let params = InlayHintParams {
            text_document: TextDocumentIdentifier {
                uri: Uri::from_str(uri).expect("uri"),
            },
            range: Range::new(Position::new(0, 0), Position::new(2, 0)),
            work_done_progress_params: WorkDoneProgressParams::default(),
        };
        let cancel = CancellationToken::new();
        cancel.cancel();
        let hints = handle_inlay_hint(&params, &docs, &engine, &cfg, cancel).await;
        assert!(hints.is_empty(), "pre-cancelled token must emit no hints");
        assert!(
            mock.received_requests().await.expect("requests").is_empty(),
            "pre-cancelled inlay hint must not hit upstream"
        );
    }
}
