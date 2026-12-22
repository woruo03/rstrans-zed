//! `textDocument/codeLens` for above/below-comment summaries and full-text cards.

use lsp_types::{CodeLens, CodeLensParams, Command, Position, Range};
use rstrans_engine::TranslationEngine;
use rstrans_engine::pipeline::{BatchTranslateRequest, SkipTargetLang};
use rstrans_engine::providers::TranslateMode;
use rstrans_extract::{CommentBlock, CommentLineRole};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::config::{CodeLensLayout, CodeLensPosition, ZedConfig};
use crate::doc::{DocumentManager, to_lsp_range};
use crate::features::{
    fix_cjk_markdown_emphasis, truncate_single_line, unwrap_comment_soft_newlines,
    wrap_to_lines_full,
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
    let total_lines = snapshot.line_count();
    let mut entries = Vec::with_capacity(comments.len());
    let mut texts = Vec::with_capacity(comments.len());
    for block in comments {
        let clean = block.clean_text.trim();
        if clean.is_empty() {
            continue;
        }
        // Skip trailing inline comments (`let x = 1; // note`) unless explicitly enabled.
        if !config.browse.inline_comment_lens
            && snapshot.has_code_before(block.range.start.line, block.range.start.character)
        {
            continue;
        }
        let normalized = unwrap_comment_soft_newlines(clean);
        let owned_text = normalized.into_owned();
        entries.push((to_lsp_range(block.range), owned_text.clone(), block));
        texts.push(owned_text);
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
    for ((block_range, orig, block), item) in entries.into_iter().zip(batch.items) {
        if item.skipped || item.text.trim().is_empty() || item.text.trim() == orig.trim() {
            continue;
        }
        let cleaned = fix_cjk_markdown_emphasis(&item.text);
        push_block_lenses(
            &mut lenses,
            block_range,
            block,
            orig,
            cleaned.into_owned(),
            total_lines,
            config,
        );
    }

    lenses
}

fn push_block_lenses(
    lenses: &mut Vec<CodeLens>,
    block_range: Range,
    block: &CommentBlock,
    orig: String,
    cleaned: String,
    total_lines: u32,
    config: &ZedConfig,
) {
    let max_width = config.browse.max_line_width;
    let content_lines: Vec<u32> = block
        .original_lines
        .iter()
        .filter(|meta| meta.role == CommentLineRole::Content)
        .map(|meta| meta.line)
        .collect();
    let span_lines = content_lines.len().max(
        usize::try_from(block_range.end.line.saturating_sub(block_range.start.line))
            .unwrap_or(0)
            .saturating_add(1),
    );

    if config.browse.code_lens_layout == CodeLensLayout::PerLine && span_lines > 1 {
        let wrapped = wrap_to_lines_full(&cleaned, max_width, span_lines);
        if wrapped.len() > 1 {
            let wrapped_len = wrapped.len();
            let can_shift_below = config.browse.code_lens_position == CodeLensPosition::Below
                && block_range
                    .start
                    .line
                    .saturating_add(u32::try_from(wrapped_len).unwrap_or(u32::MAX))
                    < total_lines;
            let mut args = Some(vec![Value::String(orig), Value::String(cleaned)]);
            for (offset, title) in wrapped.into_iter().enumerate() {
                let raw_line = content_lines.get(offset).copied().unwrap_or_else(|| {
                    block_range
                        .start
                        .line
                        .saturating_add(u32::try_from(offset).unwrap_or(0))
                });
                let line = if can_shift_below {
                    raw_line
                        .saturating_add(1)
                        .min(total_lines.saturating_sub(1))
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
    use super::*;
    use crate::config::BrowseMode;
    use crate::test_support::make_test_engine;
    use lsp_types::{PartialResultParams, TextDocumentIdentifier, Uri, WorkDoneProgressParams};
    use serde_json::json;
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

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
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
    async fn per_line_layout_spreads_multiline_comment_translation_across_lines() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "第一段完整译文。\n\n第二段完整译文。" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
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
    async fn per_line_single_wrapped_line_falls_back_to_block_anchor() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "单行译文" } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        let docs = DocumentManager::new();
        let uri = "file:///tmp/block_fallback.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "/*\n * body\n */\nfn demo() {}\n".to_owned(),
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
        assert_eq!(lenses.len(), 1, "single wrapped line emits one block lens");
        assert_eq!(
            lenses[0].range.start.line, 3,
            "block fallback anchors below closing */ line (line 3)"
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

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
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
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": long_translation } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.max_line_width = 80;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        cfg.browse.inline_comment_lens = true;
        cfg.browse.code_lens_layout = CodeLensLayout::Block;

        let docs = DocumentManager::new();
        let uri = "file:///tmp/full_block_lens.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            concat!(
                "//! Placeholder, code, URL, format-specifier, and glossary term protection.\n",
                "//!\n",
                "//! Uses a segment-based masking pipeline so earlier rules (fenced code, inline code, URLs)\n",
                "//! are never double-masked by later rules (format specifiers, glossary terms).\n",
                "\n",
                "use std::borrow::Cow;\n",
            )
            .to_owned(),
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
        assert_eq!(lenses.len(), 1, "expected one block lens");
        assert_eq!(
            lenses[0].range.start.line, 4,
            "anchored directly below block"
        );
        let title = lenses[0]
            .command
            .as_ref()
            .map(|c| c.title.as_str())
            .expect("command title");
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
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": long_translation } }]
            })))
            .mount(&mock)
            .await;

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.browse.mode = BrowseMode::CodeLens;
        cfg.browse.max_line_width = 80;
        cfg.browse.code_lens_position = CodeLensPosition::Below;
        cfg.browse.code_lens_layout = CodeLensLayout::PerLine;

        let docs = DocumentManager::new();
        let uri = "file:///tmp/full_per_line_lens.rs";
        docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// First very long comment line explaining details.\n// Second very long comment line adding constraints.\nfn demo() {}\n".to_owned(),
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
        assert_eq!(lenses.len(), 2, "must wrap across the 2 comment lines");
        let combined: String = lenses
            .iter()
            .map(|l| l.command.as_ref().expect("cmd").title.as_str())
            .collect();
        assert!(
            !combined.contains('…'),
            "perLine CodeLens must not truncate with ellipsis: {combined}"
        );
        assert_eq!(
            combined, long_translation,
            "wrapped lenses must preserve the entire translation"
        );
    }
}
