//! Standalone LSP feature handlers (`hover`, `inlayHint`, `codeLens`).

mod cjk;
pub(crate) mod code_lens;
pub(crate) mod hover;
pub(crate) mod inlay_hint;
mod markdown;
mod width;

use std::borrow::Cow;
use std::ops::Range as ByteRange;

use rstrans_engine::TranslationEngine;
use rstrans_engine::pipeline::{
    BatchTranslateItem, BatchTranslateRequest, PartialBatchOutcome, SkipTargetLang,
};
use rstrans_engine::providers::TranslateMode;
use rstrans_protocol::config::HoverDisplayMode;
use tokio_util::sync::CancellationToken;

use crate::config::ZedConfig;

pub(crate) use cjk::{fix_cjk_markdown_emphasis, normalize_cjk_translation_punctuation};
pub(crate) use markdown::{
    format_markdown_hard_breaks, has_backslash_hard_break, is_closing_fence, opening_fence,
    ordered_list_prefix_len, skip_backtick_run_or_span, skip_inline_code_span,
    skip_markdown_link_dest, split_doxygen_tag_prefix, split_heading_prefix,
    strip_blockquote_markers, strip_n_blockquote_markers,
};
pub(crate) use rstrans_extract::split_lines_all_eols;

use markdown::{FenceState, FenceStep, opening_fence_with_scope, unwrap_comment_soft_newlines};
use width::{truncate_single_line, wrap_to_lines_full};

/// Build a standard [`BatchTranslateRequest`] honoring the active `skip_if_target_lang` policy.
pub(crate) fn standard_batch_request(
    items: Vec<String>,
    config: &ZedConfig,
) -> BatchTranslateRequest {
    BatchTranslateRequest {
        items,
        source_lang: None,
        target_lang: None,
        skip_target_lang: SkipTargetLang::from(config.languages.skip_if_target_lang),
        mode: TranslateMode::Standard,
    }
}

/// Execute `translate_batch_partial`, returning `None` on fatal errors and preserving cached
/// or in-call translated items on upstream rate limits (`429`).
async fn translate_batch_partial_items(
    engine: &TranslationEngine,
    texts: Vec<String>,
    config: &ZedConfig,
    cancel: CancellationToken,
    feature: &'static str,
) -> Option<Vec<Option<BatchTranslateItem>>> {
    let req = standard_batch_request(texts, config);
    match engine.translate_batch_partial(req, cancel).await {
        Ok(PartialBatchOutcome::Complete(batch)) => {
            Some(batch.items.into_iter().map(Some).collect())
        }
        Ok(PartialBatchOutcome::RateLimited {
            next_retry_after_secs,
            items,
            cache_hits,
            skipped_count,
        }) => {
            tracing::debug!(
                feature,
                next_retry_after_secs,
                cache_hits,
                skipped_count,
                "batch rate-limited; emitting available entries only"
            );
            Some(items)
        }
        Err(err) => {
            tracing::debug!(feature, error = %err, "translation skipped/failed");
            None
        }
    }
}

/// Format a translated hover body relative to the original text according to `mode`.
pub(crate) fn format_hover_markdown(
    original: &str,
    translated: Cow<'_, str>,
    mode: HoverDisplayMode,
) -> String {
    match mode {
        HoverDisplayMode::Replace => translated.into_owned(),
        HoverDisplayMode::AppendBelow => format!("{original}\n\n---\n\n{translated}"),
        HoverDisplayMode::PrependAbove => format!("{translated}\n\n---\n\n{original}"),
    }
}

/// Controls whether multi-line comments are split per line into separate batch items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineSplitMode {
    /// Split multi-line comments line-by-line (and always split Doxygen tag lines).
    PerLine,
    /// Keep non-Doxygen blocks as a single item; split only when Doxygen tag lines are present.
    DoxygenOnly,
    /// Split multi-line string literals line-by-line without interpreting Doxygen tag prefixes.
    VerbatimLines,
}

/// Zero-allocation byte-range slice descriptor referencing a normalized comment string.
#[derive(Debug)]
enum LineSpec {
    /// A translatable line with optional verbatim prefix (such as a Doxygen tag) that always
    /// consumes one batch translation slot.
    Translatable {
        prefix: ByteRange<usize>,
        body: ByteRange<usize>,
    },
    /// A verbatim line (such as a fenced code block line or bare Doxygen tag) excluded from
    /// translation.
    Verbatim(ByteRange<usize>),
    /// An empty line inside a fenced code block or a blank paragraph break, preserved verbatim.
    VerbatimBlank,
}

fn subslice_range(base: &str, sub: &str) -> ByteRange<usize> {
    if sub.is_empty() {
        return 0..0;
    }
    let base_start = base.as_ptr().addr();
    let sub_start = sub.as_ptr().addr();
    debug_assert!(
        sub_start >= base_start && (sub_start - base_start) + sub.len() <= base.len(),
        "subslice must lie within base string"
    );
    let start = sub_start.saturating_sub(base_start);
    let end = (start + sub.len()).min(base.len());
    start..end
}

/// Trim, soft-unwrap, and split a comment block into [`LineSpec`] descriptors, pushing any
/// translatable payloads onto `texts`.
///
/// Returns `None` when the block is empty or produces no translatable batch items.
fn prepare_comment_block<'a>(
    clean_text: &'a str,
    mode: LineSplitMode,
    texts: &mut Vec<String>,
) -> Option<(Cow<'a, str>, Vec<LineSpec>)> {
    let clean = clean_text.trim();
    if clean.is_empty() {
        return None;
    }
    let orig = unwrap_comment_soft_newlines(clean);
    let texts_before = texts.len();
    let specs = build_line_specs(&orig, mode, texts);
    (texts.len() > texts_before).then_some((orig, specs))
}

/// Split `normalized` into zero-allocation [`LineSpec`] descriptors and append translatable
/// payloads into `texts`, keeping Doxygen tag prefixes (`@brief `, `@param width `,
/// `@throws std::invalid_argument `, etc.) and fenced code blocks verbatim and out of the
/// translation payload.
fn build_line_specs(
    normalized: &str,
    mode: LineSplitMode,
    texts: &mut Vec<String>,
) -> Vec<LineSpec> {
    let parse_doxygen = mode != LineSplitMode::VerbatimLines;
    let has_eol = normalized.contains(['\n', '\r']);
    let should_split = (matches!(mode, LineSplitMode::PerLine | LineSplitMode::VerbatimLines)
        && has_eol)
        || (parse_doxygen
            && split_lines_all_eols(normalized).any(|line| {
                opening_fence_with_scope(line).is_some()
                    || split_doxygen_tag_prefix(line.trim()).is_some()
            }));
    if should_split {
        let mut specs = Vec::new();
        let mut fence = FenceState::default();
        let mut pending_blank = false;
        for line in split_lines_all_eols(normalized) {
            if parse_doxygen {
                match fence.step(line) {
                    FenceStep::Opened => {
                        if pending_blank {
                            specs.push(LineSpec::VerbatimBlank);
                            pending_blank = false;
                        }
                        specs.push(LineSpec::Verbatim(subslice_range(normalized, line)));
                        continue;
                    }
                    FenceStep::Inside | FenceStep::Closed => {
                        if line.is_empty() {
                            specs.push(LineSpec::VerbatimBlank);
                        } else {
                            specs.push(LineSpec::Verbatim(subslice_range(normalized, line)));
                        }
                        continue;
                    }
                    FenceStep::Outside => {}
                }
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                if !specs.is_empty() {
                    pending_blank = true;
                }
                continue;
            }
            if pending_blank {
                specs.push(LineSpec::VerbatimBlank);
                pending_blank = false;
            }
            if parse_doxygen && let Some((prefix, body)) = split_doxygen_tag_prefix(trimmed) {
                if body.is_empty() {
                    let bare = prefix.trim_end();
                    if !bare.is_empty() {
                        specs.push(LineSpec::Verbatim(subslice_range(normalized, bare)));
                    }
                } else {
                    texts.push(body.to_owned());
                    specs.push(LineSpec::Translatable {
                        prefix: subslice_range(normalized, prefix),
                        body: subslice_range(normalized, body),
                    });
                }
            } else {
                texts.push(trimmed.to_owned());
                specs.push(LineSpec::Translatable {
                    prefix: 0..0,
                    body: subslice_range(normalized, trimmed),
                });
            }
        }
        specs
    } else {
        texts.push(normalized.to_owned());
        vec![LineSpec::Translatable {
            prefix: 0..0,
            body: 0..normalized.len(),
        }]
    }
}

/// Reassemble translated batch items for a single comment block, restoring verbatim Doxygen tag
/// prefixes directly into a pre-sized buffer. Always consumes every [`LineSpec::Translatable`]
/// slot in `specs` from `item_iter` so subsequent blocks remain aligned on partial failures.
/// Returns `None` if any item was missing (`None`) or nothing changed.
fn collect_block_translation(
    orig: &str,
    specs: &[LineSpec],
    item_iter: &mut impl Iterator<Item = Option<BatchTranslateItem>>,
) -> Option<String> {
    let mut any_translated = false;
    let mut any_missing = false;
    let mut has_emitted = false;
    let mut merged = String::with_capacity(orig.len());
    for spec in specs {
        match spec {
            LineSpec::VerbatimBlank => {
                if any_missing {
                    continue;
                }
                if has_emitted {
                    merged.push('\n');
                }
                has_emitted = true;
            }
            LineSpec::Verbatim(range) => {
                if any_missing {
                    continue;
                }
                if has_emitted {
                    merged.push('\n');
                }
                merged.push_str(&orig[range.clone()]);
                has_emitted = true;
            }
            LineSpec::Translatable { prefix, body } => {
                let Some(Some(item)) = item_iter.next() else {
                    any_missing = true;
                    continue;
                };
                if any_missing {
                    continue;
                }
                let prefix = &orig[prefix.clone()];
                let orig_body = &orig[body.clone()];
                let trimmed = item.text.trim();
                let translated_body: Cow<'_, str> = if item.skipped || trimmed.is_empty() {
                    Cow::Borrowed(orig_body)
                } else {
                    let fixed = fix_cjk_markdown_emphasis(trimmed);
                    if fixed.trim() != orig_body.trim() {
                        any_translated = true;
                    }
                    fixed
                };
                if prefix.is_empty() && translated_body.is_empty() {
                    continue;
                }
                if has_emitted {
                    merged.push('\n');
                }
                merged.push_str(prefix);
                merged.push_str(&translated_body);
                has_emitted = true;
            }
        }
    }
    (!any_missing && any_translated && !merged.is_empty()).then_some(merged)
}

#[cfg(test)]
mod test_helpers {
    use rstrans_engine::TranslationEngine;
    use rstrans_extract::MergeLineComments;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::config::ZedConfig;
    use crate::doc::DocumentManager;
    use crate::test_support::make_test_engine;

    pub(super) async fn mock_chat_engine(
        content: &str,
    ) -> (MockServer, ZedConfig, TranslationEngine) {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": content } }]
            })))
            .mount(&mock)
            .await;
        let (cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        (mock, cfg, engine)
    }

    pub(super) async fn mock_chat_engine_once(
        content: &str,
    ) -> (MockServer, ZedConfig, TranslationEngine) {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": content } }]
            })))
            .expect(1)
            .mount(&mock)
            .await;
        let (cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        (mock, cfg, engine)
    }

    pub(super) async fn mock_chat_status(
        status: u16,
    ) -> (MockServer, ZedConfig, TranslationEngine) {
        let mock = MockServer::start().await;
        mount_chat_status(&mock, status).await;
        let (cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        (mock, cfg, engine)
    }

    pub(super) async fn mount_chat_429(mock: &MockServer) {
        mock.reset().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "60"))
            .mount(mock)
            .await;
    }

    pub(super) async fn mount_chat_status(mock: &MockServer, status: u16) {
        mock.reset().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(status))
            .mount(mock)
            .await;
    }

    pub(super) fn open_test_doc(docs: &DocumentManager, uri: &str, lang: &str, content: &str) {
        open_test_doc_version(docs, uri, 1, lang, content);
    }

    pub(super) fn open_test_doc_version(
        docs: &DocumentManager,
        uri: &str,
        version: i32,
        lang: &str,
        content: &str,
    ) {
        docs.open(
            uri.to_owned(),
            version,
            lang.to_owned(),
            content.to_owned(),
            1_048_576,
            MergeLineComments::Enabled,
        );
    }

    pub(super) fn test_doc(uri: &str, lang: &str, content: &str) -> DocumentManager {
        let docs = DocumentManager::new();
        open_test_doc(&docs, uri, lang, content);
        docs
    }
}

#[cfg(test)]
mod tests {
    use super::test_helpers::{mock_chat_engine, mock_chat_status, mount_chat_429};
    use super::*;

    fn mock_batch_item(text: &str) -> BatchTranslateItem {
        BatchTranslateItem {
            text: text.to_owned(),
            provider_id: "mock".to_owned(),
            from_cache: false,
            skipped: false,
        }
    }

    fn mock_skipped_item(text: &str) -> BatchTranslateItem {
        BatchTranslateItem {
            text: text.to_owned(),
            provider_id: "mock".to_owned(),
            from_cache: false,
            skipped: true,
        }
    }

    #[test]
    fn formats_hover_modes() {
        assert_eq!(
            format_hover_markdown("orig", Cow::Borrowed("译文"), HoverDisplayMode::Replace),
            "译文"
        );
        assert_eq!(
            format_hover_markdown("orig", Cow::Borrowed("译文"), HoverDisplayMode::AppendBelow),
            "orig\n\n---\n\n译文"
        );
        assert_eq!(
            format_hover_markdown(
                "orig",
                Cow::Borrowed("译文"),
                HoverDisplayMode::PrependAbove
            ),
            "译文\n\n---\n\norig"
        );
    }

    #[test]
    fn build_and_collect_bare_doxygen_tags_never_panics_on_empty_body() {
        let normalized = String::from("@deprecated\n@param width Width of the sketch\n@brief");
        let mut texts = Vec::new();
        let specs = build_line_specs(&normalized, LineSplitMode::PerLine, &mut texts);
        assert_eq!(texts, vec!["Width of the sketch"]);
        assert_eq!(specs.len(), 3);

        let items = vec![Some(mock_batch_item("草图的宽度"))];
        let mut iter = items.into_iter();
        let merged = collect_block_translation(&normalized, &specs, &mut iter)
            .expect("bare tags with translated sibling should reassemble");
        assert_eq!(merged, "@deprecated\n@param width 草图的宽度\n@brief");
    }

    #[test]
    fn build_and_collect_fenced_code_stays_verbatim_in_per_line_and_doxygen_modes() {
        let normalized = String::from(
            "Intro line\n```python\n@decorator\ndef foo():\n\n    return 1\n```\nOutro line",
        );
        let mut texts = Vec::new();
        let specs = build_line_specs(&normalized, LineSplitMode::PerLine, &mut texts);
        assert_eq!(
            texts,
            vec!["Intro line", "Outro line"],
            "fenced code lines must not be queued for translation"
        );
        let items = vec![
            Some(mock_batch_item("介绍行")),
            Some(mock_batch_item("结尾行")),
        ];
        let merged =
            collect_block_translation(&normalized, &specs, &mut items.into_iter()).expect("merged");
        assert_eq!(
            merged,
            "介绍行\n```python\n@decorator\ndef foo():\n\n    return 1\n```\n结尾行"
        );

        let doxygen =
            String::from("@brief Summary\n```py\n@staticmethod\ndef bar():\n    pass\n```");
        let mut d_texts = Vec::new();
        let d_specs = build_line_specs(&doxygen, LineSplitMode::DoxygenOnly, &mut d_texts);
        assert_eq!(
            d_texts,
            vec!["Summary"],
            "DoxygenOnly mode must keep fenced @decorator code verbatim"
        );
        let d_items = vec![Some(mock_batch_item("摘要"))];
        let d_merged = collect_block_translation(&doxygen, &d_specs, &mut d_items.into_iter())
            .expect("doxygen merged");
        assert_eq!(
            d_merged,
            "@brief 摘要\n```py\n@staticmethod\ndef bar():\n    pass\n```"
        );

        let fence_only = String::from("```rust\nlet x = 1;\n```");
        let mut f_texts = Vec::new();
        let f_specs = build_line_specs(&fence_only, LineSplitMode::PerLine, &mut f_texts);
        assert_eq!(f_texts, Vec::<String>::new());
        assert_eq!(
            collect_block_translation(&fence_only, &f_specs, &mut std::iter::empty()),
            None,
            "fence-only block with no prose must return None"
        );
    }

    #[test]
    fn build_line_specs_protects_fences_in_doxygen_only_and_preserves_paragraph_breaks() {
        let fenced_only_prose = "Intro line\n```rust\nlet x = 1;\n```\nOutro line";
        let mut d_texts = Vec::new();
        let d_specs = build_line_specs(fenced_only_prose, LineSplitMode::DoxygenOnly, &mut d_texts);
        assert_eq!(
            d_texts,
            vec!["Intro line", "Outro line"],
            "DoxygenOnly mode must keep fenced code blocks out of translation payload"
        );
        assert!(
            d_specs.iter().any(|s| matches!(s, LineSpec::Verbatim(_))),
            "fenced lines must be marked Verbatim"
        );

        let multi_para = "\n\nFirst paragraph.\n\n\nSecond paragraph.\n\n";
        let mut p_texts = Vec::new();
        let p_specs = build_line_specs(multi_para, LineSplitMode::PerLine, &mut p_texts);
        assert_eq!(p_texts, vec!["First paragraph.", "Second paragraph."]);
        let p_items = vec![
            Some(mock_batch_item("第一段。")),
            Some(mock_batch_item("第二段。")),
        ];
        let merged = collect_block_translation(multi_para, &p_specs, &mut p_items.into_iter())
            .expect("merged paragraphs");
        assert_eq!(merged, "第一段。\n\n第二段。");
        assert_eq!(format_markdown_hard_breaks(&merged), "第一段。\n\n第二段。");
    }

    #[test]
    fn collect_block_translation_consumes_all_slots_on_partial_missing_items() {
        let block = "First line\nSecond line";
        let mut texts = Vec::new();
        let specs = build_line_specs(block, LineSplitMode::PerLine, &mut texts);
        let mut iter = vec![
            None,
            Some(mock_batch_item("第二行")),
            Some(mock_batch_item("下一块")),
        ]
        .into_iter();
        assert_eq!(collect_block_translation(block, &specs, &mut iter), None);
        assert_eq!(
            iter.next().flatten().map(|i| i.text),
            Some("下一块".to_owned()),
            "must advance past both slots of the failed block"
        );
    }

    #[test]
    fn wave4_hard_break_indented_fence_and_post_norm_noop_regressions() {
        assert_eq!(
            unwrap_comment_soft_newlines("Notify the devs.\nNext line."),
            "Notify the devs.\nNext line.",
            "word ending in vs. must preserve hard line break"
        );

        let indented = "  ```rust\n  let x = 1;\n  ```";
        assert_eq!(
            unwrap_comment_soft_newlines(indented),
            indented,
            "line-0 indented opening fence must keep leading spaces"
        );

        let specs = [LineSpec::Translatable {
            prefix: 0..0,
            body: 0.."**示例：** 使用".len(),
        }];
        let mut iter = std::iter::once(Some(mock_batch_item("**示例：**使用")));
        assert_eq!(
            collect_block_translation("**示例：** 使用", &specs, &mut iter),
            None,
            "translation that normalizes back to original must not emit duplicate"
        );
    }

    #[test]
    fn blockquote_fences_are_protected_across_unwrap_specs_and_hard_breaks() {
        let bq_fence = "Intro\n> ```rust\n>let x = 1;\n> @decorator\n>\n> let y = 2;\n> ```\nOutro";
        assert_eq!(
            unwrap_comment_soft_newlines(bq_fence),
            bq_fence,
            "unwrap must keep spaceless and blank lines inside blockquote fence verbatim"
        );
        assert_eq!(
            format_markdown_hard_breaks(bq_fence),
            "Intro  \n> ```rust\n>let x = 1;\n> @decorator\n>\n> let y = 2;\n> ```\nOutro",
            "hard breaks must not append trailing spaces inside blockquote fence"
        );

        for mode in [LineSplitMode::PerLine, LineSplitMode::DoxygenOnly] {
            let mut texts = Vec::new();
            let specs = build_line_specs(bq_fence, mode, &mut texts);
            assert_eq!(
                texts,
                vec!["Intro", "Outro"],
                "mode must exclude blockquote-fenced code and @decorator from MT payload"
            );
            assert!(
                specs.iter().any(|s| matches!(s, LineSpec::Verbatim(_))),
                "blockquote-fenced lines must be marked Verbatim"
            );
        }

        let unclosed = "> > ```rust\n> > let inner = 1;\n> outer quote\ncontinues here.";
        assert_eq!(
            unwrap_comment_soft_newlines(unclosed),
            "> > ```rust\n> > let inner = 1;\n> outer quote continues here.",
            "exiting nested blockquote depth terminates unclosed fence before outer quote"
        );
        let mut u_texts = Vec::new();
        let _ = build_line_specs(unclosed, LineSplitMode::PerLine, &mut u_texts);
        assert_eq!(
            u_texts,
            vec!["> outer quote", "continues here."],
            "outer quote after exited nested blockquote fence remains translatable"
        );
    }

    #[test]
    fn collect_block_translation_skips_verbatim_after_missing_and_consumes_slots() {
        let block = "First line\n```rust\nlet x = 1;\n```\n\nSecond line";
        let mut texts = Vec::new();
        let specs = build_line_specs(block, LineSplitMode::PerLine, &mut texts);
        assert_eq!(texts, vec!["First line", "Second line"]);
        let mut iter = vec![
            None,
            Some(mock_batch_item("第二行")),
            Some(mock_batch_item("下一个块")),
        ]
        .into_iter();
        assert_eq!(collect_block_translation(block, &specs, &mut iter), None);
        assert_eq!(
            iter.next().flatten().map(|i| i.text),
            Some("下一个块".to_owned()),
            "must still consume all batch slots when Verbatim/VerbatimBlank follow a missing item"
        );
    }

    #[test]
    fn standard_batch_request_maps_skip_target_lang_policy() {
        let mut cfg = ZedConfig::default();
        cfg.languages.skip_if_target_lang = true;
        let skip_req = standard_batch_request(vec!["hello".to_owned()], &cfg);
        assert_eq!(skip_req.items, vec!["hello"]);
        assert_eq!(skip_req.source_lang, None);
        assert_eq!(skip_req.target_lang, None);
        assert_eq!(skip_req.skip_target_lang, SkipTargetLang::Enabled);
        assert_eq!(skip_req.mode, TranslateMode::Standard);

        cfg.languages.skip_if_target_lang = false;
        let keep_req = standard_batch_request(vec!["你好".to_owned()], &cfg);
        assert_eq!(keep_req.skip_target_lang, SkipTargetLang::Disabled);
    }

    #[tokio::test]
    async fn translate_batch_partial_items_handles_complete_rate_limited_and_error() {
        let (mock, cfg, engine) = mock_chat_engine("已缓存条目").await;
        let complete = translate_batch_partial_items(
            &engine,
            vec!["Cached entry".to_owned()],
            &cfg,
            CancellationToken::new(),
            "test",
        )
        .await
        .expect("complete outcome");
        assert_eq!(complete.len(), 1);
        assert_eq!(
            complete[0].as_ref().map(|item| item.text.as_str()),
            Some("已缓存条目")
        );

        // Rate-limited batch preserves cached slot and returns None for uncached slot.
        mount_chat_429(&mock).await;
        let partial = translate_batch_partial_items(
            &engine,
            vec!["Cached entry".to_owned(), "Uncached entry".to_owned()],
            &cfg,
            CancellationToken::new(),
            "test",
        )
        .await
        .expect("partial outcome on 429");
        assert_eq!(partial.len(), 2);
        assert_eq!(
            partial[0].as_ref().map(|item| item.text.as_str()),
            Some("已缓存条目")
        );
        assert!(partial[1].is_none(), "uncached item must be None on 429");

        // Fatal upstream 500 yields None.
        let (_mock_err, err_cfg, err_engine) = mock_chat_status(500).await;
        assert!(
            translate_batch_partial_items(
                &err_engine,
                vec!["Fatal failure".to_owned()],
                &err_cfg,
                CancellationToken::new(),
                "test",
            )
            .await
            .is_none(),
            "fatal upstream error must return None"
        );

        // Pre-cancelled token yields None.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(
            translate_batch_partial_items(
                &err_engine,
                vec!["Cancelled item".to_owned()],
                &err_cfg,
                cancelled,
                "test",
            )
            .await
            .is_none(),
            "pre-cancelled request must return None"
        );
    }

    #[test]
    fn format_hover_markdown_handles_multiline_fences_and_all_display_modes() {
        let orig = "Line 1  \nLine 2\n\n```rust\nlet x = 1;\n```";
        let trans = "第一行  \n第二行\n\n```rust\nlet x = 1;\n```";
        assert_eq!(
            format_hover_markdown(orig, Cow::Borrowed(trans), HoverDisplayMode::Replace),
            trans
        );
        assert_eq!(
            format_hover_markdown(orig, Cow::Borrowed(trans), HoverDisplayMode::AppendBelow),
            format!("{orig}\n\n---\n\n{trans}")
        );
        assert_eq!(
            format_hover_markdown(orig, Cow::Borrowed(trans), HoverDisplayMode::PrependAbove),
            format!("{trans}\n\n---\n\n{orig}")
        );
        assert_eq!(
            format_hover_markdown(
                "",
                Cow::Owned("仅译文".to_owned()),
                HoverDisplayMode::AppendBelow
            ),
            "\n\n---\n\n仅译文"
        );
    }

    #[test]
    fn blockquote_tilde_and_nested_fences_protected_across_pipelines() {
        let input = "Intro\n> > ~~~~rust\n> > ~~~\n> > let x = 1;\n> > @param not_doxygen\n> > ~~~~~\n> outer line\nwrapped here.";
        assert_eq!(
            unwrap_comment_soft_newlines(input),
            "Intro\n> > ~~~~rust\n> > ~~~\n> > let x = 1;\n> > @param not_doxygen\n> > ~~~~~\n> outer line wrapped here.",
            "nested depth-2 tilde fence must ignore shorter ~~~ and protect body"
        );
        assert_eq!(
            format_markdown_hard_breaks(input),
            "Intro  \n> > ~~~~rust\n> > ~~~\n> > let x = 1;\n> > @param not_doxygen\n> > ~~~~~\n> outer line  \nwrapped here.",
            "hard breaks must leave depth-2 blockquote tilde fence untouched"
        );
        for mode in [LineSplitMode::PerLine, LineSplitMode::DoxygenOnly] {
            let mut texts = Vec::new();
            let specs = build_line_specs(input, mode, &mut texts);
            assert_eq!(
                texts,
                vec!["Intro", "> outer line", "wrapped here."],
                "nested blockquote tilde fence lines must stay out of translation payload"
            );
            assert_eq!(
                specs
                    .iter()
                    .filter(|s| matches!(s, LineSpec::Verbatim(_)))
                    .count(),
                5,
                "all 5 fence lines must be Verbatim"
            );
        }
    }

    #[test]
    fn prepare_comment_block_filters_empty_bare_tags_and_fences() {
        let mut texts = Vec::new();
        assert!(prepare_comment_block("   \n\t ", LineSplitMode::PerLine, &mut texts).is_none());
        assert!(prepare_comment_block("@return", LineSplitMode::PerLine, &mut texts).is_none());
        assert!(
            prepare_comment_block(
                "```rust\nlet x = 1;\n```",
                LineSplitMode::PerLine,
                &mut texts
            )
            .is_none()
        );
        assert_eq!(texts, Vec::<String>::new());

        let (orig, specs) = prepare_comment_block(
            "  Hello\n  world.  ",
            LineSplitMode::DoxygenOnly,
            &mut texts,
        )
        .expect("non-empty comment");
        assert_eq!(orig, "Hello world.");
        assert_eq!(specs.len(), 1);
        assert_eq!(texts, vec!["Hello world."]);
    }

    #[test]
    fn build_line_specs_verbatim_lines_preserves_doxygen_and_fences_across_eols() {
        let text = "\nFirst line\r\n@param foo bar\r\r```rust\nlet x = 1;\n```\n";
        let mut texts = Vec::new();
        let specs = build_line_specs(text, LineSplitMode::VerbatimLines, &mut texts);
        assert_eq!(
            texts,
            vec![
                "First line",
                "@param foo bar",
                "```rust",
                "let x = 1;",
                "```"
            ],
            "VerbatimLines must translate @param and fenced lines verbatim"
        );
        assert!(
            specs.iter().any(|s| matches!(s, LineSpec::VerbatimBlank)),
            "blank line between non-empty lines must emit VerbatimBlank"
        );
        assert!(
            !specs.iter().any(|s| matches!(s, LineSpec::Verbatim(_))),
            "VerbatimLines must never emit Verbatim fence specs"
        );

        let mut single_texts = Vec::new();
        let single_specs = build_line_specs(
            "@param literal",
            LineSplitMode::VerbatimLines,
            &mut single_texts,
        );
        assert_eq!(single_texts, vec!["@param literal"]);
        assert_eq!(single_specs.len(), 1);
    }

    #[test]
    fn build_line_specs_doxygen_only_plain_multiline_and_blank_before_fence() {
        let plain = "Line one.\nLine two.";
        let mut plain_texts = Vec::new();
        let plain_specs = build_line_specs(plain, LineSplitMode::DoxygenOnly, &mut plain_texts);
        assert_eq!(plain_texts, vec![plain]);
        assert_eq!(plain_specs.len(), 1);

        let with_blank = "Intro\n\n```rust\nlet x = 1;\n```";
        let mut fence_texts = Vec::new();
        let fence_specs = build_line_specs(with_blank, LineSplitMode::PerLine, &mut fence_texts);
        assert_eq!(fence_texts, vec!["Intro"]);
        assert!(
            matches!(fence_specs.get(1), Some(LineSpec::VerbatimBlank)),
            "blank line before opening fence must produce VerbatimBlank"
        );

        let single_doxy = "@brief Short summary";
        let mut doxy_texts = Vec::new();
        let doxy_specs = build_line_specs(single_doxy, LineSplitMode::DoxygenOnly, &mut doxy_texts);
        assert_eq!(doxy_texts, vec!["Short summary"]);
        assert_eq!(doxy_specs.len(), 1);
    }

    #[test]
    fn collect_block_translation_handles_skipped_empty_unchanged_and_multi_block_alignment() {
        let two_lines = "Line one\nLine two";
        let mut texts = Vec::new();
        let specs = build_line_specs(two_lines, LineSplitMode::PerLine, &mut texts);

        let all_skipped = vec![
            Some(mock_skipped_item("Line one")),
            Some(mock_skipped_item("Line two")),
        ];
        assert_eq!(
            collect_block_translation(two_lines, &specs, &mut all_skipped.into_iter()),
            None,
            "all skipped items must return None"
        );

        let mixed_skip = vec![
            Some(mock_skipped_item("Ignored text")),
            Some(mock_batch_item("第二行")),
        ];
        assert_eq!(
            collect_block_translation(two_lines, &specs, &mut mixed_skip.into_iter()).as_deref(),
            Some("Line one\n第二行"),
            "skipped line must keep original body alongside translated sibling"
        );

        let empty_translation = vec![Some(mock_batch_item("   ")), Some(mock_batch_item(""))];
        assert_eq!(
            collect_block_translation(two_lines, &specs, &mut empty_translation.into_iter()),
            None,
            "whitespace-only translations must fall back to original and emit None"
        );

        assert_eq!(
            collect_block_translation(two_lines, &specs, &mut std::iter::empty()),
            None,
            "exhausted iterator must return None cleanly"
        );

        // 3-slot block with middle None followed by a 1-slot block.
        let three_lines = "@brief A\n@deprecated\n@param x B\n@return C";
        let mut b1_texts = Vec::new();
        let b1_specs = build_line_specs(three_lines, LineSplitMode::PerLine, &mut b1_texts);
        assert_eq!(b1_texts, vec!["A", "B", "C"]);
        let b2_text = "Block two";
        let mut b2_texts = Vec::new();
        let b2_specs = build_line_specs(b2_text, LineSplitMode::PerLine, &mut b2_texts);

        let mut iter = vec![
            Some(mock_batch_item("甲")),
            None,
            Some(mock_batch_item("丙")),
            Some(mock_batch_item("第二块")),
        ]
        .into_iter();
        assert_eq!(
            collect_block_translation(three_lines, &b1_specs, &mut iter),
            None,
            "partial None in middle slot must drop block 1"
        );
        assert_eq!(
            collect_block_translation(b2_text, &b2_specs, &mut iter).as_deref(),
            Some("第二块"),
            "block 2 must receive its exact slot without cross-block shift"
        );
    }
}
