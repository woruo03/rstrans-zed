//! `textDocument/codeLens` and `codeLens/resolve` for above-comment summaries and full-text cards.

use lsp_types::{CodeLens, CodeLensParams, Command, Position, Range};
use rstrans_engine::TranslationEngine;
use rstrans_engine::pipeline::{BatchTranslateRequest, SkipTargetLang};
use rstrans_engine::providers::TranslateMode;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::config::{CodeLensLayout, CodeLensPosition, ZedConfig};
use crate::doc::{DocumentManager, to_lsp_range};
use crate::features::{
    fix_cjk_markdown_emphasis, resolve_payload_translation, truncate_single_line,
    unwrap_comment_soft_newlines, wrap_to_lines,
};

/// LSP `workspace/executeCommand` name triggered when clicking a translated `CodeLens` in Zed.
pub const SHOW_TRANSLATION_COMMAND: &str = "rstrans.showTranslation";

/// Batch-translate eligible comment blocks and emit ready-to-display `CodeLenses` bound to
/// `rstrans.showTranslation`.
pub async fn handle_code_lens(
    params: &CodeLensParams,
    docs: &DocumentManager,
    engine: &TranslationEngine,
    config: &ZedConfig,
    cancel: CancellationToken,
) -> Vec<CodeLens> {
    if !config.browse.mode.code_lens_enabled() {
        return Vec::new();
    }

    let uri = params.text_document.uri.as_str();
    let Some(snapshot) = docs.snapshot(uri) else {
        return Vec::new();
    };

    let comments = snapshot.comments();
    let total_lines = docs.line_count(uri);
    let mut entries = Vec::with_capacity(comments.len());
    let mut texts = Vec::with_capacity(comments.len());
    for (idx, block) in comments.iter().enumerate() {
        let clean = block.clean_text.trim();
        if clean.is_empty() {
            continue;
        }
        // Skip trailing inline comments (`let x = 1; // note`) unless explicitly enabled.
        if !config.browse.inline_comment_lens
            && docs.has_code_before(uri, block.range.start.line, block.range.start.character)
        {
            continue;
        }
        entries.push((to_lsp_range(block.range), idx));
        texts.push(unwrap_comment_soft_newlines(clean).into_owned());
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

    let mut lenses = Vec::with_capacity(entries.len());
    for ((block_range, idx), item) in entries.into_iter().zip(batch.items) {
        if item.skipped || item.text.trim().is_empty() {
            continue;
        }
        let orig = unwrap_comment_soft_newlines(comments[idx].clean_text.trim());
        if item.text.trim() == orig.trim() {
            continue;
        }
        let cleaned = fix_cjk_markdown_emphasis(&item.text);
        push_block_lenses(
            &mut lenses,
            block_range,
            &orig,
            &cleaned,
            total_lines,
            config,
        );
    }

    lenses
}

fn push_block_lenses(
    lenses: &mut Vec<CodeLens>,
    block_range: Range,
    orig: &str,
    cleaned: &str,
    total_lines: u32,
    config: &ZedConfig,
) {
    let max_width = config.browse.max_line_width;
    let span_lines = usize::try_from(block_range.end.line.saturating_sub(block_range.start.line))
        .unwrap_or(0)
        .saturating_add(1);
    let mut args = Some(vec![json!(orig), json!(cleaned)]);

    if config.browse.code_lens_layout == CodeLensLayout::PerLine && span_lines > 1 {
        let wrapped = wrap_to_lines(cleaned, max_width, span_lines);
        let wrapped_len = wrapped.len();
        let base_line = match config.browse.code_lens_position {
            CodeLensPosition::Above => block_range.start.line,
            CodeLensPosition::Below => {
                if block_range.end.line.saturating_add(1) < total_lines {
                    block_range.start.line.saturating_add(1)
                } else {
                    block_range.start.line
                }
            }
        };
        for (offset, title) in wrapped.into_iter().enumerate() {
            let line = base_line.saturating_add(u32::try_from(offset).unwrap_or(0));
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
    lenses.push(CodeLens {
        range: anchor_range,
        command: Some(Command {
            title: truncate_single_line(cleaned, max_width),
            command: SHOW_TRANSLATION_COMMAND.to_owned(),
            arguments: args,
        }),
        data: None,
    });
}

/// Fallback `codeLens/resolve` handler for clients passing unresolved lens payloads.
pub async fn handle_code_lens_resolve(
    mut lens: CodeLens,
    engine: &TranslationEngine,
    config: &ZedConfig,
    cancel: CancellationToken,
) -> CodeLens {
    let Some((payload, translated)) =
        resolve_payload_translation(lens.data.take(), engine, config, cancel).await
    else {
        return lens;
    };
    let cleaned = fix_cjk_markdown_emphasis(&translated);
    let title = truncate_single_line(&cleaned, payload.max_line_width);
    lens.command = Some(Command {
        title,
        command: SHOW_TRANSLATION_COMMAND.to_owned(),
        arguments: Some(vec![json!(payload.text), json!(cleaned.as_ref())]),
    });
    lens
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BrowseMode;
    use lsp_types::{PartialResultParams, TextDocumentIdentifier, Uri, WorkDoneProgressParams};
    use rstrans_protocol::config::{ProviderConfig, ProviderType};
    use std::str::FromStr;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn make_params(uri: &str) -> CodeLensParams {
        CodeLensParams {
            text_document: TextDocumentIdentifier {
                uri: Uri::from_str(uri).expect("uri"),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        }
    }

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
    async fn skips_inline_comments_by_default_and_includes_when_enabled() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "独立注释" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_engine(format!("{}/v1", mock.uri()));
        let docs = DocumentManager::new();
        let uri = "file:///tmp/lens.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// Standalone comment\nlet x = 1; // Trailing comment\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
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
            0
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
        assert_eq!(lenses.len(), 1);
        assert_eq!(lenses[0].range.start.line, 0);
        assert_eq!(
            lenses[0].command.as_ref().map(|c| c.title.as_str()),
            Some("独立注释")
        );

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
        assert_eq!(lenses_below.len(), 1);
        assert_eq!(lenses_below[0].range.start.line, 1);
    }

    #[tokio::test]
    async fn resolve_returns_lens_unchanged_when_data_missing_or_malformed() {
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

        let bare = CodeLens {
            range: lsp_types::Range::default(),
            command: None,
            data: Some(serde_json::json!("not-a-payload")),
        };
        let resolved =
            handle_code_lens_resolve(bare, &engine, &cfg, CancellationToken::new()).await;
        assert!(resolved.command.is_none());
        assert!(resolved.data.is_none());
    }

    #[tokio::test]
    async fn per_line_layout_spreads_multiline_comment_translation_across_lines() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "第一段完整译文。\n\n第二段完整译文。" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_engine(format!("{}/v1", mock.uri()));
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/perline.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "/// First paragraph.\n///\n/// Second paragraph.\npub fn demo() {}\n".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );

        let lenses = handle_code_lens(
            &make_params(uri),
            &docs,
            &engine,
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(lenses.len(), 2);
        assert_eq!(lenses[0].range.start.line, 1);
        assert_eq!(lenses[1].range.start.line, 2);
        assert_eq!(
            lenses[0].command.as_ref().map(|c| c.title.as_str()),
            Some("第一段完整译文。")
        );
        assert_eq!(
            lenses[1].command.as_ref().map(|c| c.title.as_str()),
            Some("第二段完整译文。")
        );
    }

    #[tokio::test]
    async fn per_line_below_at_eof_stays_within_document_line_bounds() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "第一行译文\n第二行译文" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_engine(format!("{}/v1", mock.uri()));
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/eof_lens.rs";
        // Comment ends on the final line (2 lines total: lines 0 and 1).
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// First line at EOF\n// Second line at EOF".to_owned(),
            1_048_576,
            rstrans_extract::MergeLineComments::Enabled,
        );

        let total_lines = docs.line_count(uri);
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
}
