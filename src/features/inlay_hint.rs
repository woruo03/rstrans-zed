//! `textDocument/inlayHint` and `inlayHint/resolve` for read-only end-of-line comment contrast.

use lsp_types::{
    InlayHint, InlayHintLabel, InlayHintParams, InlayHintTooltip, MarkupContent, MarkupKind,
    Position,
};
use rstrans_engine::TranslationEngine;
use rstrans_engine::pipeline::{BatchTranslateRequest, SkipTargetLang};
use rstrans_engine::providers::TranslateMode;
use tokio_util::sync::CancellationToken;

use crate::config::ZedConfig;
use crate::doc::{DocumentManager, to_rstrans_range};
use crate::features::{
    fix_cjk_markdown_emphasis, resolve_payload_translation, trimmed_fingerprint,
    truncate_single_line, unwrap_comment_soft_newlines,
};

/// Batch-translate comments inside the visible `params.range` and return ready-to-render
/// read-only end-of-line inlay hints.
///
/// Zed renders `label` directly from `textDocument/inlayHint` (and drops empty-label hints
/// without calling `inlayHint/resolve`), so visible-range comments are batch-translated here
/// and cached in SQLite/L1 for instant subsequent scrolls.
pub async fn handle_inlay_hint(
    params: &InlayHintParams,
    docs: &DocumentManager,
    engine: &TranslationEngine,
    config: &ZedConfig,
    cancel: CancellationToken,
) -> Vec<InlayHint> {
    if !config.browse.mode.inlay_hint_enabled() {
        return Vec::new();
    }

    let uri = params.text_document.uri.as_str();
    let Some(snapshot) = docs.snapshot(uri) else {
        return Vec::new();
    };

    let visible = to_rstrans_range(params.range);
    let blocks = snapshot.comments_in_ranges(&[visible], 0);

    let mut meta = Vec::with_capacity(blocks.len());
    let mut texts = Vec::with_capacity(blocks.len());
    for block in blocks {
        let clean = block.clean_text.trim();
        if clean.is_empty() {
            continue;
        }
        let normalized = unwrap_comment_soft_newlines(clean);
        meta.push((
            Position {
                line: block.range.end.line,
                character: block.range.end.character,
            },
            trimmed_fingerprint(&normalized),
        ));
        texts.push(normalized.into_owned());
    }
    if texts.is_empty() {
        return Vec::new();
    }

    let skip = SkipTargetLang::from(config.languages.skip_if_target_lang);
    let req = BatchTranslateRequest {
        items: texts,
        source_lang: None,
        target_lang: None,
        skip_target_lang: skip,
        mode: TranslateMode::Standard,
    };
    let Ok(batch) = engine.translate_batch(req, cancel).await else {
        return Vec::new();
    };

    let mut hints = Vec::with_capacity(meta.len());
    for ((pos, orig_fp), item) in meta.into_iter().zip(batch.items) {
        if item.skipped || item.text.trim().is_empty() || trimmed_fingerprint(&item.text) == orig_fp
        {
            continue;
        }
        let cleaned = fix_cjk_markdown_emphasis(&item.text);
        let summary = truncate_single_line(&cleaned, config.browse.max_line_width);
        hints.push(InlayHint {
            position: pos,
            label: InlayHintLabel::String(summary),
            kind: None,
            text_edits: None,
            tooltip: Some(InlayHintTooltip::MarkupContent(MarkupContent {
                kind: MarkupKind::Markdown,
                value: cleaned.into_owned(),
            })),
            padding_left: Some(true),
            padding_right: Some(false),
            data: None,
        });
    }

    hints
}

/// Fallback `inlayHint/resolve` handler for clients that pass unresolved hint payloads.
pub async fn handle_inlay_hint_resolve(
    mut hint: InlayHint,
    engine: &TranslationEngine,
    config: &ZedConfig,
    cancel: CancellationToken,
) -> InlayHint {
    let Some((payload, translated)) =
        resolve_payload_translation(hint.data.take(), engine, config, cancel).await
    else {
        return hint;
    };
    let cleaned = fix_cjk_markdown_emphasis(&translated);
    let summary = truncate_single_line(&cleaned, payload.max_line_width);
    hint.label = InlayHintLabel::String(summary);
    hint.tooltip = Some(InlayHintTooltip::MarkupContent(MarkupContent {
        kind: MarkupKind::Markdown,
        value: cleaned.into_owned(),
    }));
    hint
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BrowseMode;
    use lsp_types::{Range, TextDocumentIdentifier, Uri, WorkDoneProgressParams};
    use rstrans_protocol::config::{ProviderConfig, ProviderType};
    use std::str::FromStr;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn make_engine(base_url: String) -> (ZedConfig, TranslationEngine) {
        let cfg = ZedConfig {
            providers: vec![ProviderConfig {
                id: "mock".to_owned(),
                r#type: ProviderType::OpenaiCompatible,
                enabled: true,
                mirror: None,
                base_url: Some(base_url),
                model: Some("test".to_owned()),
                api_key_secret: None,
                api_key_env: None,
                api_key: Some("k".to_owned()),
                rate_limit: None,
                batch: None,
                timeout_ms: Some(5_000),
            }],
            ..ZedConfig::default()
        };
        let rt_cfg = cfg.to_runtime_config().expect("rt cfg");
        let cache = rstrans_cache::TranslationCache::open(
            rstrans_cache::CacheBackend::InMemory,
            rt_cfg.cache.clone(),
        )
        .expect("cache");
        let engine = TranslationEngine::new(
            rt_cfg,
            std::sync::Arc::new(crate::store::CacheStoreAdapter::new(cache)),
        )
        .expect("engine");
        (cfg, engine)
    }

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

        let (mut cfg, engine) = make_engine(format!("{}/v1", mock.uri()));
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
                .is_empty()
        );

        cfg.browse.mode = BrowseMode::InlayHint;
        let hints =
            handle_inlay_hint(&params, &docs, &engine, &cfg, CancellationToken::new()).await;
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].position.line, 0);
        assert!(hints[0].text_edits.is_none());
        match &hints[0].label {
            InlayHintLabel::String(s) => assert_eq!(s, "第一条注释"),
            InlayHintLabel::LabelParts(_) => panic!("expected string inlay hint label"),
        }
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

        let (mut cfg, engine) = make_engine(format!("{}/v1", mock.uri()));
        cfg.browse.mode = BrowseMode::InlayHint;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/echo.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// First line
// second line
fn a() {}
"
            .to_owned(),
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
    async fn resolve_returns_hint_unchanged_when_data_missing_or_malformed() {
        let cfg = ZedConfig::default();
        let rt_cfg = cfg.to_runtime_config().expect("rt cfg");
        let cache = rstrans_cache::TranslationCache::open(
            rstrans_cache::CacheBackend::InMemory,
            rt_cfg.cache.clone(),
        )
        .expect("cache");
        let engine = TranslationEngine::new(
            rt_cfg,
            std::sync::Arc::new(crate::store::CacheStoreAdapter::new(cache)),
        )
        .expect("engine");

        let bare = InlayHint {
            position: Position::new(0, 0),
            label: InlayHintLabel::String(String::new()),
            kind: None,
            text_edits: None,
            tooltip: None,
            padding_left: None,
            padding_right: None,
            data: Some(serde_json::json!({"bad": 1})),
        };
        let resolved =
            handle_inlay_hint_resolve(bare, &engine, &cfg, CancellationToken::new()).await;
        assert!(resolved.tooltip.is_none());
        assert!(resolved.data.is_none());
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

        let (mut cfg, engine) = make_engine(format!("{}/v1", mock.uri()));
        cfg.browse.mode = BrowseMode::InlayHint;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/bold_hint.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// **Example:** use channel
fn a() {}
"
            .to_owned(),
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
}
