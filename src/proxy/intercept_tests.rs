//! Unit tests for `src/proxy/intercept.rs`, organized by concern:
//! - `markdown_split`: Markdown block/fence/table/blockquote/sentence splitting & `MarkedString` handling
//! - `link_masking`: Inline links, shortcut/full reference links (`std::sync`), compound Rustdoc types,
//!   `SYM`/`<code>` tokens, orphaned backticks, and unbalanced backtick sanitization
//! - `diagnostics_and_hover`: RPC IDs, `rust-analyzer` `actions` preservation, hover timeout/cache
//!   warming, diagnostic generation/alignment, and event-driven hot-reload

use super::*;

fn batch_item(text: &str) -> rstrans_engine::pipeline::BatchTranslateItem {
    rstrans_engine::pipeline::BatchTranslateItem {
        text: text.to_owned(),
        provider_id: "google2".to_owned(),
        from_cache: false,
        skipped: false,
    }
}

fn prose_texts(segs: &[HoverSegment]) -> Vec<String> {
    segs.iter()
        .filter_map(|s| match s {
            HoverSegment::Prose { sentences, .. } => Some(sentences.join(" ")),
            HoverSegment::Verbatim(_) => None,
        })
        .collect()
}

mod markdown_split {
    use super::*;
    use serde_json::json;

    #[test]
    fn keeps_clangd_heading_and_code_verbatim_while_translating_doxygen_prose() {
        let md = "### function `epoll_wait`\n\n---\n\nWaits for events on an epoll instance.\n\n```cpp\nint epoll_wait(int epfd, struct epoll_event *events, int maxevents, int timeout);\n```";
        let segs = split_hover_markdown(md, ClangdHeadingMode::KeepVerbatim);
        assert_eq!(
            prose_texts(&segs),
            vec!["Waits for events on an epoll instance."]
        );
        assert!(
            segs.iter()
                .any(|s| matches!(s, HoverSegment::Verbatim(v) if v.contains("int epoll_wait")))
        );
    }

    #[test]
    fn unwraps_rustdoc_soft_newlines_preserves_code_blocks_and_protects_links() {
        let md = concat!(
            "```rust\npub mod sync\n```\n\n",
            "## Message passing\n\n",
            "The most common form of synchronization in a Tokio program is message\n",
            "passing. Use [`oneshot` channel](https://docs.rs/tokio/1.55.0/tokio/sync/oneshot/index.html).\n\n",
            "```rust\nlet (tx, rx) = oneshot::channel();\n```\n\n",
            "[task]: https://docs.rs/tokio/1.55.0/tokio/task/index.html"
        );
        let segs = split_hover_markdown(md, ClangdHeadingMode::KeepVerbatim);

        let texts = prose_texts(&segs);
        assert_eq!(texts.len(), 2);
        assert_eq!(texts[0], "Message passing");
        assert_eq!(
            texts[1],
            "The most common form of synchronization in a Tokio program is message passing. Use [`oneshot` channel](`LNK0`)."
        );

        let translated_items = vec![
            batch_item("消息传递"),
            batch_item("Tokio 程序中最常见的同步方式是消息传递。"),
            batch_item("使用 [ `oneshot` 通道 ]( `LNK0` )。"),
        ];

        let reassembled =
            reassemble_hover_markdown(md, &segs, &translated_items).expect("reassembled");
        assert!(reassembled.contains("```rust\npub mod sync\n```"));
        assert!(reassembled.contains("## 消息传递"));
        assert!(reassembled.contains(
            "[`oneshot` 通道](https://docs.rs/tokio/1.55.0/tokio/sync/oneshot/index.html)"
        ));
        assert!(reassembled.contains("```rust\nlet (tx, rx) = oneshot::channel();\n```"));
        assert!(reassembled.contains("[task]: https://docs.rs/tokio/1.55.0/tokio/task/index.html"));
    }

    #[test]
    fn preserves_markdown_tables_and_never_leaks_empty_quote_prefix() {
        let md = concat!(
            "> \n\n",
            "Regular paragraph after empty quote.\n\n",
            "| Channel | Producers |\n",
            "| --- | --- |\n",
            "| oneshot | single |"
        );
        let segs = split_hover_markdown(md, ClangdHeadingMode::KeepVerbatim);
        let prose: Vec<(&str, String)> = segs
            .iter()
            .filter_map(|s| match s {
                HoverSegment::Prose {
                    prefix, sentences, ..
                } => Some((prefix.as_str(), sentences.join(" "))),
                HoverSegment::Verbatim(_) => None,
            })
            .collect();
        assert_eq!(
            prose,
            vec![("", "Regular paragraph after empty quote.".to_owned())]
        );
        assert!(segs.iter().any(|s| matches!(
            s,
            HoverSegment::Verbatim(v)
                if v == "| Channel | Producers |\n| --- | --- |\n| oneshot | single |"
        )));
    }

    #[test]
    fn handles_nested_parens_in_urls_tilde_fences_unclosed_fences_and_crlf() {
        let md = "See [Rust](https://en.wikipedia.org/wiki/Rust_(programming_language))\r\nwith wrap.\r\n\r\n~~~rust\r\nlet a = 1;\r\n~~~\r\n\r\n```c\r\nint unclosed = 0;";
        let segs = split_hover_markdown(md, ClangdHeadingMode::KeepVerbatim);
        assert_eq!(prose_texts(&segs), vec!["See [Rust](`LNK0`) with wrap."]);

        let targets = match &segs[0] {
            HoverSegment::Prose { link_targets, .. } => link_targets.clone(),
            HoverSegment::Verbatim(_) => panic!("expected prose"),
        };
        assert_eq!(
            targets,
            vec![MaskedLink::Target {
                label: "Rust".to_owned(),
                target: "https://en.wikipedia.org/wiki/Rust_(programming_language)".to_owned(),
            }]
        );
        assert_eq!(
            restore_markdown_links("参见 [Rust](`LNK0`)。", &targets),
            "参见 [Rust](https://en.wikipedia.org/wiki/Rust_(programming_language))。"
        );
        assert!(
            segs.iter()
                .any(|s| matches!(s, HoverSegment::Verbatim(v) if v.contains("let a = 1;")))
        );
        assert!(
            segs.iter()
                .any(|s| matches!(s, HoverSegment::Verbatim(v) if v.contains("int unclosed = 0;")))
        );
    }

    #[test]
    fn wraps_marked_string_language_items_as_code_blocks_before_splitting() {
        let result = json!({
            "contents": [
                { "language": "go", "value": "func Dial(network, address string) (Conn, error)" },
                "Dial connects to the address on the named network."
            ]
        });
        let md = extract_hover_markdown(&result).expect("markdown");
        let segs = split_hover_markdown(&md, ClangdHeadingMode::KeepVerbatim);
        assert_eq!(
            prose_texts(&segs),
            vec!["Dial connects to the address on the named network."]
        );
        assert!(
            segs.iter()
                .any(|s| matches!(s, HoverSegment::Verbatim(v) if v.contains("func Dial")))
        );

        let single_code = json!({
            "contents": { "language": "rust", "value": "pub fn spawn<T>(future: T)" }
        });
        let single_md = extract_hover_markdown(&single_code).expect("single code md");
        let single_segs = split_hover_markdown(&single_md, ClangdHeadingMode::KeepVerbatim);
        assert!(
            single_segs
                .iter()
                .all(|s| matches!(s, HoverSegment::Verbatim(_))),
            "single-object MarkedString code signature must never be treated as translatable prose"
        );

        let mut legacy = json!({
            "contents": { "language": "rust", "value": "legacy" }
        });
        assert!(set_hover_markdown(&mut legacy, "translated".to_owned()));
        assert!(legacy["contents"].get("language").is_none());
        assert_eq!(legacy["contents"]["kind"], "markdown");
        assert_eq!(legacy["contents"]["value"], "translated");
    }

    #[test]
    fn handles_bare_blockquote_separator_and_cjk_bold_emphasis() {
        let md = "> First quote paragraph.\n>\n> Second quote paragraph.";
        let segs = split_hover_markdown(md, ClangdHeadingMode::KeepVerbatim);
        let prose: Vec<(&str, String)> = segs
            .iter()
            .filter_map(|s| match s {
                HoverSegment::Prose {
                    prefix, sentences, ..
                } => Some((prefix.as_str(), sentences.join(" "))),
                HoverSegment::Verbatim(_) => None,
            })
            .collect();
        assert_eq!(
            prose,
            vec![
                ("> ", "First quote paragraph.".to_owned()),
                ("> ", "Second quote paragraph.".to_owned()),
            ]
        );

        assert_eq!(
            fix_cjk_markdown_emphasis("**示例：**使用 oneshot 通道"),
            "**示例：** 使用 oneshot 通道"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("** 示例： **使用 `**ptr`"),
            "**示例：** 使用 `**ptr`"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("**示例：** 已有空格不重复加"),
            "**示例：** 已有空格不重复加"
        );
        assert_eq!(
            fix_cjk_markdown_emphasis("***斜粗体***保留"),
            "***斜粗体***保留"
        );
    }

    #[test]
    fn coalesces_compound_rustdoc_types_and_splits_span_heavy_paragraphs_by_sentence() {
        let input = "Additionally, the return value of this function is [`fmt::Result`](https://doc.rust-lang.org/Result) which is a type alias of [`Result`](https://doc.rust-lang.org/core/result)`<(), `[`std::fmt::Error`](https://doc.rust-lang.org/Error)`>`. Formatting implementations should ensure that they propagate errors from the [`Formatter`](https://doc.rust-lang.org/Formatter) (e.g., when calling [`write!`](https://doc.rust-lang.org/write)). However, they should never return errors spuriously.";
        let segs = split_hover_markdown(input, ClangdHeadingMode::KeepVerbatim);
        let HoverSegment::Prose {
            sentences,
            link_targets,
            ..
        } = &segs[0]
        else {
            panic!("expected prose");
        };
        assert_eq!(sentences.len(), 3);
        assert_eq!(
            sentences[0],
            "Additionally, the return value of this function is `SYM0` which is a type alias of `SYM1`."
        );
        assert!(sentences[1].contains("(e.g., when calling `SYM3`)"));
        assert_eq!(
            sentences[2],
            "However, they should never return errors spuriously."
        );
        assert_eq!(
            link_targets[1],
            MaskedLink::Full(
                "[`Result`](https://doc.rust-lang.org/core/result)`<(), `[`std::fmt::Error`](https://doc.rust-lang.org/Error)`>`"
                    .to_owned()
            )
        );
    }

    #[test]
    fn handles_blockquote_fences_nested_spaceless_quotes_indented_fences_and_pipeless_tables() {
        let md = concat!(
            "> ```rust\n",
            "> let x = 1;\n",
            "> ```\n\n",
            ">text without space\n\n",
            "> > nested quote line.\n\n",
            "> - quoted list item.\n\n",
            "    ```\n",
            "    indented fence literal\n",
            "    ```\n\n",
            "Col A | Col B\n",
            "--- | ---\n",
            "val 1 | val 2\n\n",
            "After table prose."
        );
        let segs = split_hover_markdown(md, ClangdHeadingMode::KeepVerbatim);
        assert!(segs.iter().any(|s| matches!(
            s,
            HoverSegment::Verbatim(v) if v == "> ```rust\n> let x = 1;\n> ```"
        )));
        assert!(segs.iter().any(|s| matches!(
            s,
            HoverSegment::Prose { prefix, sentences, .. }
                if prefix == ">" && sentences == &["text without space"]
        )));
        assert!(segs.iter().any(|s| matches!(
            s,
            HoverSegment::Prose { prefix, sentences, .. }
                if prefix == "> > " && sentences == &["nested quote line."]
        )));
        assert!(segs.iter().any(|s| matches!(
            s,
            HoverSegment::Prose { prefix, sentences, .. }
                if prefix == "> - " && sentences == &["quoted list item."]
        )));
        assert!(segs.iter().any(|s| matches!(
            s,
            HoverSegment::Verbatim(v) if v.contains("indented fence literal")
        )));
        assert!(segs.iter().any(|s| matches!(
            s,
            HoverSegment::Verbatim(v) if v == "Col A | Col B\n--- | ---\nval 1 | val 2"
        )));
        assert!(segs.iter().any(|s| matches!(
            s,
            HoverSegment::Prose { sentences, .. } if sentences == &["After table prose."]
        )));
    }

    #[test]
    fn recognizes_extended_clangd_signature_headings() {
        for heading in [
            "### union `Value`",
            "### enum-constant `Ok`",
            "### local-variable `buf`",
            "### static-field `COUNT`",
            "### parameter `fd`",
            "### concept `Readable`",
            "### template-param `T`",
            "### typedef `usize`",
            "### constructor `Foo::Foo`",
            "### destructor `Foo::~Foo`",
            "### conversion-operator `operator bool`",
        ] {
            assert!(
                is_clangd_signature_heading(heading),
                "expected clangd heading to match: {heading}"
            );
        }
        assert!(!is_clangd_signature_heading("### Overview"));
    }

    #[test]
    fn split_sentences_handles_macros_decimals_digit_paren_starts_abbrevs_and_unclosed_tick() {
        assert_eq!(
            split_sentences("Calls panic! `SYM0` on error. Next sentence."),
            vec!["Calls panic! `SYM0` on error.", "Next sentence."]
        );
        assert_eq!(
            split_sentences("Threshold is 3.14 seconds. 2nd phase begins. (See note.)"),
            vec![
                "Threshold is 3.14 seconds.",
                "2nd phase begins.",
                "(See note.)"
            ]
        );
        assert_eq!(
            split_sentences("See approx. 10 units, resp. 20 units. Ref. sec. 3 works."),
            vec![
                "See approx. 10 units, resp. 20 units.",
                "Ref. sec. 3 works."
            ]
        );
        assert_eq!(
            split_sentences("Unclosed `tick here. Second sentence still splits."),
            vec!["Unclosed `tick here.", "Second sentence still splits."]
        );
    }

    #[test]
    fn reassemble_returns_none_when_only_sym_backticks_were_stripped() {
        let md = "Use [`Foo`](https://example.com/Foo).";
        let segs = split_hover_markdown(md, ClangdHeadingMode::KeepVerbatim);
        let items = vec![batch_item("Use SYM0.")];
        assert!(reassemble_hover_markdown(md, &segs, &items).is_none());
    }

    #[test]
    fn unclosed_blockquote_fence_terminates_when_exiting_blockquote() {
        let md = concat!(
            "> ```rust\n",
            "> let x = 1;\n",
            "\n",
            "This paragraph must be translated."
        );
        let segs = split_hover_markdown(md, ClangdHeadingMode::KeepVerbatim);
        assert!(
            segs.iter()
                .any(|s| matches!(s, HoverSegment::Verbatim(v) if v.contains("let x = 1;"))),
            "blockquote fence must stay Verbatim: {segs:?}"
        );
        assert_eq!(
            prose_texts(&segs),
            vec!["This paragraph must be translated."]
        );

        let md_tight = "> ```rust\n> let x = 1;\nImmediate prose line.";
        let segs_tight = split_hover_markdown(md_tight, ClangdHeadingMode::KeepVerbatim);
        assert_eq!(prose_texts(&segs_tight), vec!["Immediate prose line."]);
    }

    #[test]
    fn handles_setext_h1_indented_star_code_and_nested_blockquote_fence_depth() {
        let md = concat!(
            "Title Line\n",
            "===\n\n",
            "    int x = 1;\n",
            "    * ptr = 2;\n\n",
            "> > ```rust\n",
            "> > let inner = 1;\n",
            "> outer prose after nested fence.\n\n",
            "    indented before table\n",
            "| A | B |\n",
            "| --- | --- |\n",
            "| 1 | 2 |"
        );
        let segs = split_hover_markdown(md, ClangdHeadingMode::KeepVerbatim);
        assert!(
            segs.iter()
                .any(|s| matches!(s, HoverSegment::Verbatim(v) if v == "==="))
        );
        assert!(segs.iter().any(|s| matches!(
            s,
            HoverSegment::Verbatim(v) if v.contains("int x = 1;") && v.contains("* ptr = 2;")
        )));
        assert!(segs.iter().any(|s| matches!(
            s,
            HoverSegment::Verbatim(v) if v == "> > ```rust\n> > let inner = 1;"
        )));
        assert!(segs.iter().any(|s| matches!(
            s,
            HoverSegment::Prose { prefix, sentences, .. }
                if prefix == "> " && sentences == &["outer prose after nested fence."]
        )));
        assert!(segs.iter().any(|s| matches!(
            s,
            HoverSegment::Verbatim(v) if v == "| A | B |\n| --- | --- |\n| 1 | 2 |"
        )));
    }

    #[test]
    fn reassemble_returns_none_when_only_sym_backticks_stripped_on_soft_wrap_or_ref_link() {
        // Soft-wrapped English where MT leaves text untranslated and only strips backticks.
        let wrapped = "Use [`Foo`](https://example.com/Foo)\nhere.";
        let wrapped_segs = split_hover_markdown(wrapped, ClangdHeadingMode::KeepVerbatim);
        assert!(
            reassemble_hover_markdown(wrapped, &wrapped_segs, &[batch_item("Use SYM0 here.")])
                .is_none(),
            "soft-wrapped untranslated hover must return None instead of duplicating English"
        );
        assert!(
            reassemble_hover_markdown(wrapped, &wrapped_segs, &[batch_item("在这里使用 SYM0。")])
                .is_some(),
            "genuinely translated soft-wrapped hover must still return Some"
        );

        // Resolved shortcut reference link where MT only strips placeholder backticks.
        let ref_md = "Use [`Foo`] here.\n\n[`Foo`]: https://example.com/Foo";
        let ref_segs = split_hover_markdown(ref_md, ClangdHeadingMode::KeepVerbatim);
        assert!(
            reassemble_hover_markdown(ref_md, &ref_segs, &[batch_item("Use SYM0 here.")]).is_none(),
            "resolved ref-link hover with no real translation must return None"
        );

        // Tight single-newline block followed by horizontal rule.
        let tight = "Use [`Foo`](https://example.com/Foo).\n---";
        let tight_segs = split_hover_markdown(tight, ClangdHeadingMode::KeepVerbatim);
        assert!(
            reassemble_hover_markdown(tight, &tight_segs, &[batch_item("Use SYM0.")]).is_none(),
            "tight-block hover with only stripped SYM backticks must return None"
        );
    }

    #[test]
    fn blockquote_handles_headings_horizontal_rules_and_hard_breaks() {
        let md = concat!(
            "> ## Safety\n",
            "> Caller must uphold invariants.\n",
            ">   ### Indented Title\n",
            "> ---\n",
            "> - - -\n",
            "> Line 1\\\n",
            "> Line 2  \n",
            "> Line 3\n",
            "> - Item 1\\\n",
            "> After list item\n\n",
            "    > indented code not blockquote"
        );
        let segs = split_hover_markdown(md, ClangdHeadingMode::KeepVerbatim);
        let prose: Vec<(&str, Vec<&str>)> = segs
            .iter()
            .filter_map(|s| match s {
                HoverSegment::Prose {
                    prefix, sentences, ..
                } => Some((
                    prefix.as_str(),
                    sentences.iter().map(String::as_str).collect(),
                )),
                HoverSegment::Verbatim(_) => None,
            })
            .collect();
        assert_eq!(
            prose,
            vec![
                ("> ## ", vec!["Safety"]),
                ("> ", vec!["Caller must uphold invariants."]),
                (">   ### ", vec!["Indented Title"]),
                ("> ", vec!["Line 1"]),
                ("> ", vec!["Line 2"]),
                ("> ", vec!["Line 3"]),
                ("> - ", vec!["Item 1"]),
                ("> ", vec!["After list item"]),
            ]
        );
        let verbatims: Vec<&str> = segs
            .iter()
            .filter_map(|s| match s {
                HoverSegment::Verbatim(v) => Some(v.as_str()),
                HoverSegment::Prose { .. } => None,
            })
            .collect();
        assert_eq!(
            verbatims,
            vec!["> ---", "> - - -", "    > indented code not blockquote"]
        );
    }

    #[test]
    fn gfm_table_terminates_before_heading_blockquote_list_or_hr_with_pipe() {
        let cases = [
            (
                "| A | B |\n| --- | --- |\n| 1 | 2 |\n## Heading | Pipe",
                "## ",
                "Heading | Pipe",
            ),
            (
                "| A | B |\n| --- | --- |\n| 1 | 2 |\n> quote | pipe",
                "> ",
                "quote | pipe",
            ),
            (
                "| A | B |\n| --- | --- |\n| 1 | 2 |\n- supports `a | b`",
                "- ",
                "supports `a | b`",
            ),
            (
                "| A | B |\n| --- | --- |\n| 1 | 2 |\n1. mode | flag",
                "1. ",
                "mode | flag",
            ),
        ];
        for (md, expected_prefix, expected_text) in cases {
            let segs = split_hover_markdown(md, ClangdHeadingMode::KeepVerbatim);
            assert_eq!(segs.len(), 2, "table must terminate before block: {segs:?}");
            assert!(matches!(
                &segs[0],
                HoverSegment::Verbatim(v) if v == "| A | B |\n| --- | --- |\n| 1 | 2 |"
            ));
            assert!(matches!(
                &segs[1],
                HoverSegment::Prose { prefix, sentences, .. }
                    if prefix == expected_prefix && sentences == &[expected_text]
            ));
        }

        let hr_md = "| A | B |\n| --- | --- |\n| 1 | 2 |\n---";
        let hr_segs = split_hover_markdown(hr_md, ClangdHeadingMode::KeepVerbatim);
        assert_eq!(hr_segs.len(), 2);
        assert!(matches!(&hr_segs[1], HoverSegment::Verbatim(v) if v == "---"));
    }

    #[test]
    fn extract_hover_markdown_uses_dynamic_fence_for_inner_backticks_and_skips_empty_array_items() {
        let array_result = json!({
            "contents": [
                "",
                { "language": "markdown", "value": "```rust\nlet x = 1;\n```" },
                "",
                { "value": "" },
                "Prose after fenced marked string.",
                ""
            ]
        });
        let md = extract_hover_markdown(&array_result).expect("array markdown");
        assert_eq!(
            md,
            "````markdown\n```rust\nlet x = 1;\n```\n````\n\nProse after fenced marked string."
        );
        let segs = split_hover_markdown(&md, ClangdHeadingMode::KeepVerbatim);
        assert_eq!(segs.len(), 2);
        assert!(matches!(
            &segs[0],
            HoverSegment::Verbatim(v) if v == "````markdown\n```rust\nlet x = 1;\n```\n````"
        ));
        assert_eq!(
            prose_texts(&segs),
            vec!["Prose after fenced marked string."]
        );

        let single_result = json!({
            "contents": { "language": "markdown", "value": "```rust\nfn demo() {}\n```" }
        });
        let single_md = extract_hover_markdown(&single_result).expect("single markdown");
        assert_eq!(single_md, "````markdown\n```rust\nfn demo() {}\n```\n````");
        let single_segs = split_hover_markdown(&single_md, ClangdHeadingMode::KeepVerbatim);
        assert_eq!(single_segs.len(), 1);
        assert!(matches!(&single_segs[0], HoverSegment::Verbatim(_)));

        assert_eq!(match_html_code_span("<code></code>", 0), Some(13));
        assert_eq!(match_html_code_span("<code></cod>", 0), None);
    }
}

mod link_masking {
    use super::*;

    #[test]
    fn mask_markdown_links_ignores_brackets_inside_inline_code() {
        let (masked, targets) = mask_markdown_links(
            "Call `arr[0](x)` or ``m[1](y)`` or read [docs](https://example.com).",
        );
        assert_eq!(
            masked,
            "Call `arr[0](x)` or ``m[1](y)`` or read [docs](`LNK0`)."
        );
        assert_eq!(
            targets,
            vec![MaskedLink::Target {
                label: "docs".to_owned(),
                target: "https://example.com".to_owned(),
            }]
        );
    }

    #[test]
    fn restores_links_with_fullwidth_parens_spaces_empty_labels_and_bare_lnk_reattach() {
        let targets = vec![MaskedLink::Target {
            label: "oneshot channel".to_owned(),
            target: "https://docs.rs/tokio/sync/oneshot/index.html".to_owned(),
        }];
        assert_eq!(
            restore_markdown_links("[ oneshot通道 ]（ LNK0 ）支持发送", &targets),
            "[oneshot通道](https://docs.rs/tokio/sync/oneshot/index.html)支持发送"
        );
        assert_eq!(
            restore_markdown_links("[ 文档 ](` LNK0 `)说明", &targets),
            "[文档](https://docs.rs/tokio/sync/oneshot/index.html)说明"
        );
        assert_eq!(
            restore_markdown_links("［ oneshot通道 ］（ ` LNK0 ` ）支持发送", &targets),
            "[oneshot通道](https://docs.rs/tokio/sync/oneshot/index.html)支持发送"
        );
        // Dropped `[` and `]` -> drop `(LNK0)` cleanly instead of leaking raw `(https://...)`.
        assert_eq!(
            restore_markdown_links("oneshot通道 （ LNK0 ）支持发送", &targets),
            "oneshot通道支持发送"
        );
        // Empty `[]` -> fall back to original English label.
        assert_eq!(
            restore_markdown_links("归属于某个特定 [](`LNK0`)。", &targets),
            "归属于某个特定 [oneshot channel](https://docs.rs/tokio/sync/oneshot/index.html)。"
        );
        // MT kept `[内存围栏]` but stripped parens around `LNK0` -> reattach `(target)`.
        assert_eq!(
            restore_markdown_links("[内存围栏] LNK0 确保顺序", &targets),
            "[内存围栏](https://docs.rs/tokio/sync/oneshot/index.html) 确保顺序"
        );
        // Bare `LNK0` without brackets -> drop cleanly.
        assert_eq!(
            restore_markdown_links(
                "使用常量初始化器（例如AtomicBool::new LNK0进行初始化。",
                &targets
            ),
            "使用常量初始化器（例如AtomicBool::new 进行初始化。"
        );
    }

    #[test]
    fn masks_pure_code_symbol_links_and_html_code_tags_as_single_sym_tokens() {
        let input = r"If [`Arc<T>`](https://doc.rust-lang.org/alloc/sync/struct.Arc.html) implements [`Send`](https://doc.rust-lang.org/core/marker/trait.Send.html), then <code>Arc\<[RefCell\<T>](https://doc.rust-lang.org/core/cell/struct.RefCell.html)\></code> would too; see [the book](https://doc.rust-lang.org/book/).";
        let (masked, targets) = mask_markdown_links(input);
        assert_eq!(
            masked,
            "If `SYM0` implements `SYM1`, then `SYM2` would too; see [the book](`LNK3`)."
        );
        assert_eq!(targets.len(), 4);

        let translated = "如果 `SYM0` 实现了 ` SYM1 `，那么 SYM2 也应该如此；参见 [本书](`LNK3`)。";
        assert_eq!(
            restore_markdown_links(translated, &targets),
            r"如果 [`Arc<T>`](https://doc.rust-lang.org/alloc/sync/struct.Arc.html) 实现了 [`Send`](https://doc.rust-lang.org/core/marker/trait.Send.html)，那么 <code>Arc\<[RefCell\<T>](https://doc.rust-lang.org/core/cell/struct.RefCell.html)\></code> 也应该如此；参见 [本书](https://doc.rust-lang.org/book/)。"
        );
    }

    #[test]
    fn consumes_orphaned_backticks_around_sym_and_sanitizes_unbalanced_backticks() {
        let targets = vec![
            MaskedLink::Full("[`Arc<T>`](https://doc.rust-lang.org/Arc)".to_owned()),
            MaskedLink::Full("[`Pointer`](https://doc.rust-lang.org/Pointer)".to_owned()),
        ];
        assert_eq!(
            restore_markdown_links("库可能会选择 SYM0` 以赋予灵活性，p ⇒ `SYM1", &targets),
            "库可能会选择 [`Arc<T>`](https://doc.rust-lang.org/Arc) 以赋予灵活性，p ⇒ [`Pointer`](https://doc.rust-lang.org/Pointer)"
        );
        assert_eq!(
            sanitize_unbalanced_backticks("但是，库可能会选择Arc<T>`以赋予库使用者更大的灵活性。"),
            "但是，库可能会选择Arc<T>以赋予库使用者更大的灵活性。"
        );
        assert_eq!(
            sanitize_unbalanced_backticks("Arc<T>` 以赋予 `Rc<T>` 灵活性。"),
            "Arc<T> 以赋予 `Rc<T>` 灵活性。"
        );
        assert_eq!(
            sanitize_unbalanced_backticks(
                "不是 ` [Sync](https://doc.rust-lang.org/Sync)，那么 <code>Arc</code> 也应该是。`RefCell<T>`"
            ),
            "不是  [Sync](https://doc.rust-lang.org/Sync)，那么 <code>Arc</code> 也应该是。`RefCell<T>`"
        );
        assert!(matches!(
            sanitize_unbalanced_backticks("使用 `Arc<T>` 和 `Mutex<T>`。"),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn protects_std_thread_join_handle_spawn_join_sentence_with_or_without_backticks() {
        let with_ticks = "To learn when a thread completes, it is necessary to capture the [`JoinHandle`](https://doc.rust-lang.org/stable/std/thread/join_handle/struct.JoinHandle.html) object that is returned by the call to [`spawn`](https://doc.rust-lang.org/stable/std/thread/functions/fn.spawn.html), which provides a [`join`](https://doc.rust-lang.org/stable/std/thread/join_handle/struct.JoinHandle.html#method.join) method:";
        let (masked, targets) = mask_markdown_links(with_ticks);
        assert_eq!(
            masked,
            "To learn when a thread completes, it is necessary to capture the `SYM0` object that is returned by the call to `SYM1`, which provides a `SYM2` method:"
        );
        assert_eq!(targets.len(), 3);
        let restored = restore_markdown_links(
            "要了解线程何时完成，需要捕获调用 `SYM1` 返回的 `SYM0` 对象，该对象提供了一个 SYM2` 方法：",
            &targets,
        );
        assert_eq!(
            sanitize_unbalanced_backticks(&restored),
            "要了解线程何时完成，需要捕获调用 [`spawn`](https://doc.rust-lang.org/stable/std/thread/functions/fn.spawn.html) 返回的 [`JoinHandle`](https://doc.rust-lang.org/stable/std/thread/join_handle/struct.JoinHandle.html) 对象，该对象提供了一个 [`join`](https://doc.rust-lang.org/stable/std/thread/join_handle/struct.JoinHandle.html#method.join) 方法："
        );

        let (masked_bare, bare_targets) = mask_markdown_links(
            "Capture [JoinHandle](https://doc.rust-lang.org/JoinHandle) from [the docs](https://doc.rust-lang.org/).",
        );
        assert_eq!(masked_bare, "Capture `SYM0` from [the docs](`LNK1`).");
        assert!(matches!(bare_targets[0], MaskedLink::Full(_)));
        assert!(matches!(bare_targets[1], MaskedLink::Target { .. }));
    }

    #[test]
    fn resolves_std_sync_shortcut_reference_links_and_preserves_all_list_items() {
        let md = concat!(
            "- [memory fences] to ensure memory accesses are made visible.\n",
            "- [atomic operations] to ensure simultaneous access is safe.\n\n",
            "[memory fences]: https://doc.rust-lang.org/stable/std/sync/atomic/fn.fence.html\n",
            "[atomic operations]: https://doc.rust-lang.org/stable/std/sync/atomic/index.html\n\n",
            "- [`Arc`]: Atomically Reference-Counted pointer.\n\n",
            "- [`Barrier`]: Ensures multiple threads wait.\n\n",
            "- [`Condvar`]: Condition Variable.\n\n",
            "- [`mpsc`]: Multi-producer, single-consumer queues.\n\n",
            "- [`mpmc`]: Multi-producer, multi-consumer queues.\n\n",
            "- [`Mutex`]: Mutual Exclusion mechanism.\n\n",
            "- [`Once`]: One-time initialization.\n\n",
            "- [`OnceLock`]: One-time variable initialization.\n\n",
            "- [`LazyLock`]: Lazy variable initialization.\n\n",
            "- [`RwLock`]: Reader-writer lock.\n\n",
            "[`Arc`]: https://doc.rust-lang.org/stable/std/sync/struct.Arc.html\n",
            "[`Barrier`]: https://doc.rust-lang.org/stable/std/sync/struct.Barrier.html\n",
            "[`Condvar`]: https://doc.rust-lang.org/stable/std/sync/struct.Condvar.html\n",
            "[`mpsc`]: https://doc.rust-lang.org/stable/std/sync/mpsc/index.html\n",
            "[`mpmc`]: crate::sync::mpmc\n",
            "[`Mutex`]: https://doc.rust-lang.org/stable/std/sync/struct.Mutex.html\n",
            "[`Once`]: https://doc.rust-lang.org/stable/std/sync/struct.Once.html\n",
            "[`OnceLock`]: https://doc.rust-lang.org/stable/std/sync/struct.OnceLock.html\n",
            "[`RwLock`]: https://doc.rust-lang.org/stable/std/sync/struct.RwLock.html"
        );

        let segs = split_hover_markdown(md, ClangdHeadingMode::KeepVerbatim);
        let prose_items: Vec<String> = segs
            .iter()
            .flat_map(|s| match s {
                HoverSegment::Prose { sentences, .. } => sentences.as_slice(),
                HoverSegment::Verbatim(_) => &[],
            })
            .cloned()
            .collect();

        // 2 primitive items + all 10 synchronization objects = 12 prose items (none dropped!).
        assert_eq!(prose_items.len(), 12);
        assert_eq!(
            prose_items[0],
            "[memory fences](`LNK0`) to ensure memory accesses are made visible."
        );
        assert_eq!(
            prose_items[1],
            "[atomic operations](`LNK0`) to ensure simultaneous access is safe."
        );
        // Every defined symbol link (including `Condvar`, `mpsc`, `mpmc`, `Mutex`) is masked as `SYM0`.
        assert!(prose_items[2].starts_with("`SYM0`:"));
        assert!(prose_items[4].starts_with("`SYM0`:")); // Condvar
        assert!(prose_items[5].starts_with("`SYM0`:")); // mpsc
        assert!(prose_items[6].starts_with("`SYM0`:")); // mpmc (unresolved crate:: path preserved!)
        assert!(prose_items[7].starts_with("`SYM0`:")); // Mutex

        let translated = vec![
            batch_item("[内存围栏](`LNK0`) 确保内存访问可见。"),
            batch_item("[原子操作](`LNK0`) 确保同时访问安全。"),
            batch_item("`SYM0`：原子引用计数指针。"),
            batch_item("`SYM0`：屏障。"),
            batch_item("`SYM0`：条件变量。"),
            batch_item("`SYM0`：多生产者单消费者队列。"),
            batch_item("`SYM0`：多生产者多消费者队列。"),
            batch_item("`SYM0`：互斥锁。"),
            batch_item("`SYM0`：一次性初始化。"),
            batch_item("`SYM0`：一次性变量初始化。"),
            batch_item("[`LazyLock`]：延迟变量初始化。"),
            batch_item("`SYM0`：读写锁。"),
        ];
        let reassembled = reassemble_hover_markdown(md, &segs, &translated).expect("reassembled");
        assert!(reassembled.contains(
            "[内存围栏](https://doc.rust-lang.org/stable/std/sync/atomic/fn.fence.html)"
        ));
        assert!(
            reassembled.contains(
                "[原子操作](https://doc.rust-lang.org/stable/std/sync/atomic/index.html)"
            )
        );
        assert!(reassembled.contains(
            "- [`Condvar`](https://doc.rust-lang.org/stable/std/sync/struct.Condvar.html)：条件变量。"
        ));
        assert!(reassembled.contains("- [`mpmc`]：多生产者多消费者队列。"));
        assert!(reassembled.contains(
            "- [`Mutex`](https://doc.rust-lang.org/stable/std/sync/struct.Mutex.html)：互斥锁。"
        ));
    }

    #[test]
    fn resolves_local_file_and_command_ref_links_and_cjk_lenticular_brackets() {
        let md = concat!(
            "- [memory fences] ensure visibility.
",
            "- [atomic operations] prevent UB.
",
            "- [`Arc`]: Atomically Reference-Counted pointer.
",
            "- [`Barrier`]: Ensures multiple threads wait.

",
            "[memory fences]: file:///home/user/.rustup/toolchains/stable/lib/rustlib/src/rust/library/core/src/sync/atomic.rs#L123
",
            "[atomic operations]: <file:///home/user/.rustup/toolchains/stable/lib/rustlib/src/rust/library/core/src/sync/atomic.rs>
",
            "[`Arc`]: file:///home/user/.rustup/toolchains/stable/lib/rustlib/src/rust/library/alloc/src/sync.rs#L42
",
            "[`Barrier`]: command:rust-analyzer.gotoLocation?%5B%5D
",
        );

        let segs = split_hover_markdown(md, ClangdHeadingMode::Translate);
        let prose_items: Vec<&str> = segs
            .iter()
            .flat_map(|s| match s {
                HoverSegment::Prose { sentences, .. } => {
                    sentences.iter().map(String::as_str).collect()
                }
                HoverSegment::Verbatim(_) => Vec::new(),
            })
            .collect();
        // Exactly 4 prose bullets; the 4 `file://` / `command:` ref defs stay Verbatim.
        assert_eq!(prose_items.len(), 4);
        assert_eq!(prose_items[0], "[memory fences](`LNK0`) ensure visibility.");
        assert_eq!(prose_items[1], "[atomic operations](`LNK0`) prevent UB.");
        assert_eq!(
            prose_items[2],
            "`SYM0`: Atomically Reference-Counted pointer."
        );
        assert_eq!(prose_items[3], "`SYM0`: Ensures multiple threads wait.");

        let translated = vec![
            batch_item("【内存围栏】(`LNK0`) 确保可见性。"),
            batch_item("[原子操作] `LNK0` 防止未定义行为。"),
            batch_item("`SYM0`：原子引用计数指针。"),
            batch_item("`SYM0`：确保多个线程等待。"),
        ];
        let reassembled = reassemble_hover_markdown(md, &segs, &translated).expect("reassembled");
        assert!(reassembled.contains(
            "[内存围栏](file:///home/user/.rustup/toolchains/stable/lib/rustlib/src/rust/library/core/src/sync/atomic.rs#L123)"
        ));
        assert!(reassembled.contains(
            "[原子操作](file:///home/user/.rustup/toolchains/stable/lib/rustlib/src/rust/library/core/src/sync/atomic.rs)"
        ));
        assert!(reassembled.contains(
            "- [`Arc`](file:///home/user/.rustup/toolchains/stable/lib/rustlib/src/rust/library/alloc/src/sync.rs#L42)：原子引用计数指针。"
        ));
        assert!(reassembled.contains(
            "- [`Barrier`](command:rust-analyzer.gotoLocation?%5B%5D)：确保多个线程等待。"
        ));
        assert!(!reassembled.contains("【内存围栏】"));
    }

    #[test]
    fn masks_nested_brackets_html_code_links_unresolved_full_refs_and_html_fragments() {
        // Nested brackets inside inline code spans in links.
        let (masked, targets) = mask_markdown_links(
            "See [`[T]`](https://example.com/slice) and [`Foo[0]`](https://example.com/foo) and [`[T; N]`](https://example.com/arr).",
        );
        assert_eq!(masked, "See `SYM0` and `SYM1` and `SYM2`.");
        assert_eq!(
            targets,
            vec![
                MaskedLink::Full("[`[T]`](https://example.com/slice)".to_owned()),
                MaskedLink::Full("[`Foo[0]`](https://example.com/foo)".to_owned()),
                MaskedLink::Full("[`[T; N]`](https://example.com/arr)".to_owned()),
            ]
        );

        // `[<code>Foo</code>](url)` must not leak literal `SYM0`, and supports attributes/case.
        let (masked_html, html_targets) = mask_markdown_links(
            r#"Uses [<code>Foo</code>](https://example.com) and [<code class="rust">Bar</code>](https://example.com/b)."#,
        );
        assert_eq!(masked_html, "Uses `SYM0` and `SYM1`.");
        assert_eq!(
            html_targets,
            vec![
                MaskedLink::Full("[<code>Foo</code>](https://example.com)".to_owned()),
                MaskedLink::Full(
                    r#"[<code class="rust">Bar</code>](https://example.com/b)"#.to_owned()
                ),
            ]
        );
        assert_eq!(
            restore_markdown_links(&masked_html, &html_targets),
            r#"Uses [<code>Foo</code>](https://example.com) and [<code class="rust">Bar</code>](https://example.com/b)."#
        );

        // Unmatched `](url)` returns None (no blind `LNK` fallback).
        let (unmatched, unmatched_targets) = mask_markdown_links("stray](https://example.com)");
        assert!(matches!(unmatched, Cow::Borrowed(_)));
        assert_eq!(unmatched_targets, []);

        // `.html#method.new` is resolvable.
        assert!(is_resolvable_link_dest("struct.Arc.html#method.new"));
        assert!(is_resolvable_link_dest("index.html?q=arc"));

        // Unresolved full ref link preserves `[m]`.
        let md = "Use [`Mutex`][m].\n\n[m]: crate::sync::Mutex";
        let segs = split_hover_markdown(md, ClangdHeadingMode::KeepVerbatim);
        let HoverSegment::Prose {
            sentences,
            link_targets,
            ..
        } = &segs[0]
        else {
            panic!("expected prose");
        };
        assert_eq!(sentences, &["Use `SYM0`."]);
        assert_eq!(link_targets, &[MaskedLink::Full("[`Mutex`][m]".to_owned())]);

        // Ref link definition with balanced `[...]` inside backticks.
        assert_eq!(
            parse_ref_link_def("[`[T]`]: https://example.com/slice"),
            Some(("`[T]`", "https://example.com/slice"))
        );
        // 4-space indented ref def must be ignored by `collect_ref_link_defs`.
        assert!(collect_ref_link_defs("    [foo]: https://example.com").is_empty());
    }

    #[test]
    fn code_label_heuristic_distinguishes_prose_emphasis_caps_and_macros() {
        assert!(!is_untranslatable_code_label("_here_"));
        assert!(!is_untranslatable_code_label("WARNING"));
        assert!(is_untranslatable_code_label("println!"));
        assert!(is_untranslatable_code_label("foo()"));
        assert!(is_untranslatable_code_label("std::sync::Arc"));
    }

    #[test]
    fn restore_markdown_links_enforces_boundaries_spacing_and_expr_backticks() {
        let mut targets: Vec<MaskedLink> = (0..11)
            .map(|i| MaskedLink::Full(format!("`X{i}`")))
            .collect();
        targets[0] = MaskedLink::Full("`ZERO`".to_owned());
        targets[10] = MaskedLink::Full("`TEN`".to_owned());

        // Strict left/right word boundaries: MY_SYM0, SYM0_bar, FOOLNK0 untouched.
        let untouched = "MY_SYM0 SYM0_bar FOOLNK0";
        assert!(matches!(
            restore_markdown_links(untouched, &targets),
            Cow::Borrowed(_)
        ));
        // SYM1 vs SYM10 must not truncate at `1`.
        assert_eq!(restore_markdown_links("`SYM10`", &targets), "`TEN`");
        // Optional single space `SYM 0` / `LNK 0`.
        assert_eq!(restore_markdown_links("`SYM 0`", &targets), "`ZERO`");
        // Avoid stranding closing backtick in `` `SYM0 + 1` ``.
        let expr = restore_markdown_links("value `SYM0 + 1` end", &targets);
        assert_eq!(expr.matches('`').count() % 2, 0, "got: {expr}");
        // Avoid double space when dropping bare LNK0.
        let lnk_targets = vec![MaskedLink::Target {
            label: "doc".to_owned(),
            target: "https://example.com".to_owned(),
        }];
        assert_eq!(
            restore_markdown_links("foo LNK0 bar", &lnk_targets),
            "foo bar"
        );
        assert_eq!(
            restore_markdown_links("[文档](`LNK 0`)", &lnk_targets),
            "[文档](https://example.com)"
        );
    }

    #[test]
    fn sanitize_unbalanced_backticks_preserves_quoted_cjk_and_repairs_even_orphans_kana_hangul() {
        // Quoted CJK literal is preserved even alongside an unbalanced backtick.
        assert_eq!(
            sanitize_unbalanced_backticks("前缀` 说明 `\"你好\"` 结尾"),
            "前缀 说明 `\"你好\"` 结尾"
        );
        // Even-count (2) orphaned backticks wrapping CJK prose are repaired.
        assert_eq!(
            sanitize_unbalanced_backticks("使用 `这是中文说明` 结束。"),
            "使用 这是中文说明 结束。"
        );
        // Japanese Kana and Korean Hangul are detected as CJK prose.
        assert_eq!(
            sanitize_unbalanced_backticks("説明 `こんにちは世界` 終わり"),
            "説明 こんにちは世界 終わり"
        );
        assert_eq!(
            sanitize_unbalanced_backticks("설명 `안녕하세요` 끝"),
            "설명 안녕하세요 끝"
        );
        // `](/` and `.html)` trigger link-swallow detection.
        assert!(contains_markdown_link_or_code_tag("see [a](/docs)"));
        assert!(contains_markdown_link_or_code_tag("see [a](index.html)"));
    }

    #[test]
    fn adjacent_nested_and_ref_code_links_mask_and_restore_without_leaking_tokens() {
        // 1. Adjacent code links: [`A`](u1)[<code>B</code>](u2) must never leak literal `SYM0`.
        let adjacent = "See [`A`](https://a)[<code>B</code>](https://b) here.";
        let (masked, targets) = mask_markdown_links(adjacent);
        assert!(
            !masked.contains("<code>") && !masked.contains("https://"),
            "masked should hide code/url: {masked}"
        );
        let restored = restore_markdown_links(&masked, &targets);
        assert_eq!(restored, adjacent);
        assert!(!restored.contains("SYM0"), "must not leak SYM0: {restored}");

        // 2. Nested link inside HTML code label: live LNK target must not be truncated.
        let nested = "See [<code>A</code>[bar](https://a)](https://b).";
        let (masked_nested, targets_nested) = mask_markdown_links(nested);
        let restored_nested = restore_markdown_links(&masked_nested, &targets_nested);
        assert_eq!(restored_nested, nested);

        // 3. HTML <code> shortcut reference link.
        let mut refs = HashMap::new();
        refs.insert(
            "<code>arc</code>".to_owned(),
            "https://doc.rust-lang.org/std/sync/struct.Arc.html".to_owned(),
        );
        let html_ref = "Use [<code>Arc</code>] safely.";
        let (masked_html_ref, targets_html_ref) = mask_markdown_links_with_refs(html_ref, &refs);
        assert!(
            masked_html_ref.contains("`SYM0`"),
            "HTML code shortcut ref must resolve and mask as SYM0: {masked_html_ref}"
        );
        assert_eq!(
            restore_markdown_links(&masked_html_ref, &targets_html_ref),
            "Use [<code>Arc</code>](https://doc.rust-lang.org/std/sync/struct.Arc.html) safely."
        );

        // 4. Backticked brackets inside full ref label: [`[T]`][`[T]`].
        let mut bracket_refs = HashMap::new();
        bracket_refs.insert("`[t]`".to_owned(), "https://example.com/slice".to_owned());
        let bracket_full = "Type [`[T]`][`[T]`] works.";
        let (masked_bf, targets_bf) = mask_markdown_links_with_refs(bracket_full, &bracket_refs);
        assert_eq!(
            restore_markdown_links(&masked_bf, &targets_bf),
            "Type [`[T]`](https://example.com/slice) works."
        );

        // 5. Shortcut ref link followed by unclosed `[` falls back to shortcut lookup.
        let mut arc_refs = HashMap::new();
        arc_refs.insert("arc".to_owned(), "https://example.com/arc".to_owned());
        let shortcut_unclosed = "See [Arc][unclosed";
        let (masked_su, targets_su) = mask_markdown_links_with_refs(shortcut_unclosed, &arc_refs);
        assert_eq!(
            restore_markdown_links(&masked_su, &targets_su),
            "See [Arc](https://example.com/arc)[unclosed"
        );
    }

    #[test]
    fn preserves_multi_backtick_inner_ticks_and_avoids_corrupting_orphaned_sym_or_ref_defs() {
        // Multi-backtick span containing inner single backtick must keep inner run intact.
        assert_eq!(
            sanitize_unbalanced_backticks("Use ``a `b` c`` and stray` end"),
            "Use ``a `b` c`` and stray end"
        );

        // Orphaned `SYM0 before a balanced `code` span must consume the orphaned tick safely.
        let targets = vec![MaskedLink::Full(
            "[`Foo`](https://example.com/Foo)".to_owned(),
        )];
        assert_eq!(
            restore_markdown_links("见 `SYM0 说明 `code` 结束", &targets),
            "见 [`Foo`](https://example.com/Foo) 说明 `code` 结束"
        );

        // Real inline code span followed by a link must NOT absorb an earlier unclosed backtick
        // or literal `SYM0` placeholder emitted into `out`.
        let (masked_orphan, orphan_targets) =
            mask_markdown_links("See `foo`[<code>B</code>](https://b) and `x`");
        assert_eq!(masked_orphan, "See `SYM0` and `x`");
        assert_eq!(
            orphan_targets,
            vec![MaskedLink::Full(
                "`foo`[<code>B</code>](https://b)".to_owned()
            )]
        );
        let (masked_sym_adj, sym_adj_targets) =
            mask_markdown_links("See [`A`](https://a) x`[<code>B</code>](https://b)");
        assert_eq!(masked_sym_adj, "See `SYM0` x``SYM1`");
        assert_eq!(
            sym_adj_targets,
            vec![
                MaskedLink::Full("[`A`](https://a)".to_owned()),
                MaskedLink::Full("[<code>B</code>](https://b)".to_owned()),
            ],
            "unclosed backtick after `SYM0` must never coalesce `SYM0` into `SYM1`"
        );
        assert_eq!(
            restore_markdown_links(&masked_sym_adj, &sym_adj_targets),
            "See [`A`](https://a) x`[<code>B</code>](https://b)",
            "restoring after an unclosed literal backtick must not leak an extra backtick"
        );

        // parse_ref_link_def rejects unclosed `<...` and stray `]` not followed by `:`.
        assert!(parse_ref_link_def("[foo]: <https://example.com").is_none());
        assert!(parse_ref_link_def("[foo] bar]: https://example.com").is_none());
        assert_eq!(
            parse_ref_link_def("[foo]: <https://example.com/a b>"),
            Some(("foo", "https://example.com/a b"))
        );

        // `.html#` and `.html?` trigger link-swallow detection inside single backticks.
        assert!(contains_markdown_link_or_code_tag(
            "[m](struct.Arc.html#method.new)"
        ));
        assert!(contains_markdown_link_or_code_tag("[m](index.html?q=1)"));
    }

    #[test]
    fn restores_sym_after_unclosed_literal_backtick_without_forging_double_ticks() {
        // An unclosed literal backtick immediately before a masked code link produces `x``SYM1``;
        // unmasking must consume only the synthetic `SYM1` ticks and preserve the single literal tick.
        let src = "See [`A`](https://a) x`[<code>B</code>](https://b)";
        let (masked, targets) = mask_markdown_links(src);
        assert_eq!(masked, "See `SYM0` x``SYM1`");
        assert_eq!(restore_markdown_links(&masked, &targets), src);

        // Two `x``SYM` sequences on one line must never forge two ` `` ` runs that
        // `sanitize_unbalanced_backticks` would pair around intervening CJK prose and links.
        let multi_targets = [
            MaskedLink::Full("[`A`](https://a)".to_owned()),
            MaskedLink::Full("[<code>B</code>](https://b)".to_owned()),
            MaskedLink::Full("[<code>C</code>](https://c)".to_owned()),
        ];
        let translated = "参见 `SYM0` x``SYM1` 中间说明 y``SYM2`";
        let restored = restore_markdown_links(translated, &multi_targets);
        assert_eq!(
            restored,
            "参见 [`A`](https://a) x`[<code>B</code>](https://b) 中间说明 y`[<code>C</code>](https://c)"
        );
        assert!(
            !restored.contains("``"),
            "restored line must not contain forged double backticks: {restored}"
        );
        let sanitized = sanitize_unbalanced_backticks(&restored);
        assert_eq!(
            sanitized,
            "参见 [`A`](https://a) x[<code>B</code>](https://b) 中间说明 y[<code>C</code>](https://c)",
            "sanitization must drop orphaned single ticks without swallowing intervening CJK prose or links"
        );

        // Genuine double-backtick spans around SYM0 must keep both backticks intact.
        let sym0 = [MaskedLink::Full("`Arc`".to_owned())];
        assert_eq!(restore_markdown_links("``SYM0``", &sym0), "```Arc```");
        assert_eq!(
            restore_markdown_links("``SYM0 + 1``", &sym0),
            "```Arc` + 1``"
        );
    }

    #[test]
    fn restore_markdown_links_preserves_literal_lnk_when_slot_is_full_sym() {
        let targets = [MaskedLink::Full(
            "[`Arc`](https://doc.rust-lang.org/Arc)".to_owned(),
        )];
        assert_eq!(
            restore_markdown_links("See `SYM0` and linker flag LNK0 here.", &targets),
            "See [`Arc`](https://doc.rust-lang.org/Arc) and linker flag LNK0 here."
        );
        let untouched = "Linker section LNK0 only.";
        assert!(matches!(
            restore_markdown_links(untouched, &targets),
            Cow::Borrowed(s) if s == untouched
        ));
    }
}

mod diagnostics_and_hover {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn make_interceptor(base_url: String, hover_timeout_ms: u64) -> Arc<ProxyInterceptor> {
        let mut cfg = crate::test_support::mock_openai_config(base_url);
        cfg.proxy.hover_timeout_ms = hover_timeout_ms;
        Arc::new(ProxyInterceptor::test_with_config(cfg, None))
    }

    #[test]
    fn parses_numeric_and_string_rpc_ids() {
        assert_eq!(RpcId::from_json(&json!(42)), Some(RpcId::Num(42)));
        assert_eq!(
            RpcId::from_json(&json!("req-1")),
            Some(RpcId::Str("req-1".to_owned()))
        );
        assert_eq!(RpcId::from_json(&json!(null)), None);
    }

    #[test]
    fn preserves_rust_analyzer_custom_actions_when_patching_hover() {
        let mut resp = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "contents": {
                    "kind": "markdown",
                    "value": "```rust\nfn push(&mut self, value: T)\n```\n---\nAppends an element."
                },
                "range": {
                    "start": { "line": 1, "character": 4 },
                    "end": { "line": 1, "character": 8 }
                },
                "actions": [
                    { "title": "Go to Implementation", "command": "rust-analyzer.gotoLocation" }
                ]
            }
        });

        let result = resp.get_mut("result").expect("result");
        assert!(set_hover_markdown(result, "translated".to_owned()));
        assert_eq!(resp["result"]["contents"]["value"], "translated");
        assert_eq!(
            resp["result"]["actions"][0]["title"],
            "Go to Implementation"
        );
        assert_eq!(resp["result"]["range"]["start"]["line"], 1);
    }

    #[tokio::test]
    async fn empty_diagnostics_bumps_generation_and_drops_stale_translation() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(120))
                    .set_body_json(json!({
                        "choices": [{ "message": { "content": "未使用的变量" } }]
                    })),
            )
            .mount(&mock)
            .await;

        let interceptor = make_interceptor(format!("{}/v1", mock.uri()), 1500);
        let (tx, mut rx) = mpsc::channel(8);
        let _keep_open = tx.clone();

        interceptor.spawn_diagnostics_translation(
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {
                    "uri": "file:///tmp/a.rs",
                    "diagnostics": [{
                        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 3 } },
                        "message": "unused variable"
                    }]
                }
            }),
            tx.clone(),
        );

        interceptor.spawn_diagnostics_translation(
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {
                    "uri": "file:///tmp/a.rs",
                    "diagnostics": []
                }
            }),
            tx,
        );

        let recv = tokio::time::timeout(Duration::from_millis(250), rx.recv()).await;
        assert!(recv.is_err(), "stale diagnostic should have been dropped");
    }

    #[tokio::test]
    async fn diagnostic_translation_keeps_index_alignment_when_entry_lacks_message() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "类型不匹配" } }]
            })))
            .mount(&mock)
            .await;

        let interceptor = make_interceptor(format!("{}/v1", mock.uri()), 1500);
        let (tx, mut rx) = mpsc::channel(8);

        interceptor.spawn_diagnostics_translation(
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {
                    "uri": "file:///tmp/b.rs",
                    "diagnostics": [
                        { "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } } },
                        {
                            "range": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 5 } },
                            "message": "mismatched types"
                        }
                    ]
                }
            }),
            tx,
        );

        let payload = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timely")
            .expect("payload");
        let parsed: Value = serde_json::from_slice(&payload).expect("json");
        assert!(parsed["params"]["diagnostics"][0].get("message").is_none());
        let second = parsed["params"]["diagnostics"][1]["message"]
            .as_str()
            .expect("second msg");
        assert!(second.contains("mismatched types"));
        assert!(second.contains("类型不匹配"));
    }

    #[tokio::test]
    async fn hover_timeout_returns_none_and_warms_cache_for_second_hover() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(220))
                    .set_body_json(json!({
                        "choices": [{ "message": { "content": "将元素追加到集合末尾。" } }]
                    })),
            )
            .expect(1)
            .mount(&mock)
            .await;

        let interceptor = make_interceptor(format!("{}/v1", mock.uri()), 100);
        let sample = || {
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "result": {
                    "contents": { "kind": "markdown", "value": "Appends an element to the collection." }
                }
            })
        };

        let first = interceptor
            .translate_hover_response(CancellationToken::new(), sample())
            .await;
        assert!(first.is_none());

        tokio::time::sleep(Duration::from_millis(200)).await;

        let second = interceptor
            .translate_hover_response(CancellationToken::new(), sample())
            .await
            .expect("second hover must hit warmed cache");
        let md = second["result"]["contents"]["value"].as_str().expect("md");
        assert!(md.contains("将元素追加到集合末尾。"));
    }

    #[tokio::test]
    async fn hot_reloads_hover_content_mode_from_disk_and_ignores_invalid_mid_edit() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "热重载译文。" } }]
            })))
            .mount(&mock)
            .await;

        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_file = dir.path().join("rstrans.json");
        let write_cfg = |mode: &str| {
            std::fs::write(
                &cfg_file,
                serde_json::to_string(&json!({
                    "providers": [{
                        "id": "mock",
                        "type": "openaiCompatible",
                        "enabled": true,
                        "baseUrl": format!("{}/v1", mock.uri()),
                        "model": "test",
                        "apiKey": "k"
                    }],
                    "proxy": { "hoverContentMode": mode }
                }))
                .expect("json"),
            )
            .expect("write cfg");
        };

        write_cfg("appendBelow");
        let paths = ConfigPaths {
            project_standalone: Some(cfg_file.clone()),
            project_zed_settings: None,
            global_zed_settings: None,
        };
        let (initial_cfg, _) = load_config_from_paths(&paths).expect("load");
        let interceptor = Arc::new(ProxyInterceptor::test_with_config(initial_cfg, Some(paths)));

        let sample = || {
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "contents": { "kind": "markdown", "value": "Original hover text." }
                }
            })
        };

        let first = interceptor
            .translate_hover_response(CancellationToken::new(), sample())
            .await
            .expect("first hover");
        let first_val = first["result"]["contents"]["value"].as_str().expect("val");
        assert!(first_val.starts_with("Original hover text."));
        assert!(first_val.ends_with("热重载译文。"));

        std::fs::write(&cfg_file, "{ broken json").expect("write broken");
        assert!(!interceptor.reload_config());

        write_cfg("prependAbove");
        assert!(interceptor.reload_config());
        let second = interceptor
            .translate_hover_response(CancellationToken::new(), sample())
            .await
            .expect("second hover");
        let second_val = second["result"]["contents"]["value"].as_str().expect("val");
        assert!(second_val.starts_with("热重载译文。"));
        assert!(second_val.ends_with("Original hover text."));
    }

    #[tokio::test]
    async fn core_sync_atomic_hover_repairs_dropped_paren_and_preserves_markdown_table() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": {
                        "content": "原子类型可以存储在静态变量中，使用常量初始化器（如 SYM0 进行初始化。"
                    }
                }]
            })))
            .mount(&mock)
            .await;

        let interceptor = make_interceptor(format!("{}/v1", mock.uri()), 1500);
        let md = "Atomic types may be stored in static variables, initialized using constant initializers (like [`AtomicBool::new`](https://doc.rust-lang.org/stable/core/sync/atomic/struct.AtomicBool.html#method.new)).\n\n| `target_arch` | Size limit |\n| --- | --- |\n| `x86_64` | 64-bit |";
        let resp = json!({
            "jsonrpc": "2.0",
            "id": 101,
            "result": {
                "contents": { "kind": "markdown", "value": md }
            }
        });

        let translated = interceptor
            .translate_hover_response(CancellationToken::new(), resp)
            .await
            .expect("translated hover");
        let out = translated["result"]["contents"]["value"]
            .as_str()
            .expect("markdown string");
        assert!(
            out.contains("（如 [`AtomicBool::new`](https://doc.rust-lang.org/stable/core/sync/atomic/struct.AtomicBool.html#method.new)）进行初始化。"),
            "expected repaired closing paren and clean link spacing, got:\n{out}"
        );
        assert!(
            out.contains("| `target_arch` | Size limit |\n| --- | --- |\n| `x86_64` | 64-bit |"),
            "markdown table must remain intact"
        );
    }

    #[tokio::test]
    async fn serde_json_macro_hover_preserves_fenced_code_and_normalizes_cjk_spacing() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": {
                        "content": "从 JSON 字面量构造 `serde_json::Value` ： 支持对象 、 数组等（ 如 `json!({})` ） 。"
                    }
                }]
            })))
            .mount(&mock)
            .await;

        let interceptor = make_interceptor(format!("{}/v1", mock.uri()), 1500);
        let md = "Construct a `serde_json::Value` from a JSON literal.\n\n```rust\nlet v = serde_json::json!({ \"code\": 200 });\n```";
        let resp = json!({
            "jsonrpc": "2.0",
            "id": 102,
            "result": {
                "contents": { "kind": "markdown", "value": md }
            }
        });

        let translated = interceptor
            .translate_hover_response(CancellationToken::new(), resp)
            .await
            .expect("translated hover");
        let out = translated["result"]["contents"]["value"]
            .as_str()
            .expect("markdown string");
        assert!(
            out.contains(
                "从 JSON 字面量构造 `serde_json::Value`：支持对象、数组等（如 `json!({})`）。"
            ),
            "expected normalized CJK punctuation spacing, got:\n{out}"
        );
        assert!(
            out.contains("```rust\nlet v = serde_json::json!({ \"code\": 200 });\n```"),
            "fenced code block must remain untouched"
        );
    }

    #[test]
    fn unwraps_multiline_blockquote_into_single_prose_segment_and_splits_on_bare_quote() {
        let md = "> First line of a wrapped\n> blockquote note.\n>\n> Second blockquote paragraph.";
        let segs = split_hover_markdown(md, ClangdHeadingMode::KeepVerbatim);
        assert_eq!(segs.len(), 2);
        match &segs[0] {
            HoverSegment::Prose {
                prefix, sentences, ..
            } => {
                assert_eq!(prefix, "> ");
                assert_eq!(sentences, &["First line of a wrapped blockquote note."]);
            }
            HoverSegment::Verbatim(other) => panic!("expected prose blockquote, got {other:?}"),
        }
        match &segs[1] {
            HoverSegment::Prose {
                prefix, sentences, ..
            } => {
                assert_eq!(prefix, "> ");
                assert_eq!(sentences, &["Second blockquote paragraph."]);
            }
            HoverSegment::Verbatim(other) => {
                panic!("expected second prose blockquote, got {other:?}")
            }
        }
    }

    #[test]
    fn restore_markdown_links_borrows_without_allocation_when_no_placeholders_present() {
        let targets = vec![MaskedLink::Full("[`Arc`](https://example.com)".to_owned())];
        let clean = "这是一段不包含任何占位符的普通译文。";
        assert!(matches!(
            restore_markdown_links(clean, &targets),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn ends_with_abbreviation_zero_alloc_handles_case_and_multibyte_boundaries() {
        assert!(ends_with_abbreviation("See e.g."));
        assert!(ends_with_abbreviation("For example (E.G."));
        assert!(ends_with_abbreviation("例如i.e."));
        assert!(!ends_with_abbreviation("This is fooeg."));
        assert!(!ends_with_abbreviation("v"));
    }

    #[tokio::test]
    async fn diagnostic_translation_normalizes_cjk_punctuation_and_restores_code_action() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "期望 `u32` ， 找到 `&str` 。" } }]
            })))
            .mount(&mock)
            .await;

        let interceptor = make_interceptor(format!("{}/v1", mock.uri()), 1500);
        let (tx, mut rx) = mpsc::channel(4);

        interceptor.spawn_diagnostics_translation(
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {
                    "uri": "file:///tmp/diag_norm.rs",
                    "diagnostics": [{
                        "range": { "start": { "line": 2, "character": 4 }, "end": { "line": 2, "character": 9 } },
                        "message": "expected `u32`, found `&str`"
                    }]
                }
            }),
            tx,
        );

        let payload = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timely")
            .expect("payload");
        let parsed: Value = serde_json::from_slice(&payload).expect("json");
        let translated_msg = parsed["params"]["diagnostics"][0]["message"]
            .as_str()
            .expect("msg");
        assert_eq!(
            translated_msg,
            "expected `u32`, found `&str`\n期望 `u32`，找到 `&str`。"
        );

        // Quick Fix codeAction request carrying the translated message must restore exact original.
        let mut code_action_req = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "textDocument/codeAction",
            "params": {
                "textDocument": { "uri": "file:///tmp/diag_norm.rs" },
                "context": {
                    "diagnostics": [{
                        "range": { "start": { "line": 2, "character": 4 }, "end": { "line": 2, "character": 9 } },
                        "message": translated_msg
                    }]
                }
            }
        });
        assert!(interceptor.restore_code_action_diagnostics(&mut code_action_req));
        assert_eq!(
            code_action_req["params"]["context"]["diagnostics"][0]["message"],
            "expected `u32`, found `&str`"
        );
    }

    #[tokio::test]
    async fn hover_preserves_plaintext_kind_when_translating() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "纯文本悬停译文。" } }]
            })))
            .mount(&mock)
            .await;

        let interceptor = make_interceptor(format!("{}/v1", mock.uri()), 1500);
        let resp = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "result": {
                "contents": { "kind": "plaintext", "value": "Plain hover text." }
            }
        });
        let patched = interceptor
            .translate_hover_response(CancellationToken::new(), resp)
            .await
            .expect("translated");
        assert_eq!(patched["result"]["contents"]["kind"], "plaintext");
        assert!(
            patched["result"]["contents"]["value"]
                .as_str()
                .expect("str")
                .contains("纯文本悬停译文。")
        );
    }

    #[tokio::test]
    async fn diagnostics_toctou_race_cancels_slow_gen1_on_did_close() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(120))
                    .set_body_json(json!({
                        "choices": [{ "message": { "content": "不应复活的旧译文" } }]
                    })),
            )
            .mount(&mock)
            .await;

        let interceptor = make_interceptor(format!("{}/v1", mock.uri()), 1500);
        let (tx, mut rx) = mpsc::channel(4);
        let _keep_open = tx.clone();

        interceptor.spawn_diagnostics_translation(
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {
                    "uri": "file:///tmp/race.rs",
                    "diagnostics": [{
                        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 2 } },
                        "message": "old error"
                    }]
                }
            }),
            tx,
        );
        interceptor.clear_diagnostics_for_uri("file:///tmp/race.rs");

        let recv = tokio::time::timeout(Duration::from_millis(220), rx.recv()).await;
        assert!(
            recv.is_err(),
            "closed URI must never emit stale diagnostics"
        );
        assert!(!interceptor.diag_states.contains_key("file:///tmp/race.rs"));
    }

    #[test]
    fn diag_states_lru_evicts_only_oldest_uri_beyond_512_preserving_active_uri() {
        let interceptor = make_interceptor("http://127.0.0.1:1/v1".to_owned(), 1500);
        let (tx, _rx) = mpsc::channel(4);
        let active_uri = "file:///tmp/active.rs";

        // Insert active URI first.
        interceptor.spawn_diagnostics_translation(
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": { "uri": active_uri, "diagnostics": [] }
            }),
            tx.clone(),
        );
        if let Some(mut state) = interceptor.diag_states.get_mut(active_uri) {
            state.originals.push(DiagRestoreEntry {
                range: (0, 0, 0, 1),
                translated_message: "orig\n译文".to_owned(),
                original_message: "orig".to_owned(),
            });
        }

        // Fill up to 512 entries (active + 511 others).
        for i in 0..511 {
            interceptor.spawn_diagnostics_translation(
                json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/publishDiagnostics",
                    "params": { "uri": format!("file:///tmp/file_{i}.rs"), "diagnostics": [] }
                }),
                tx.clone(),
            );
        }
        assert_eq!(interceptor.diag_states.len(), MAX_TRACKED_DIAG_URIS);

        // Touch active URI via codeAction so it becomes the most recently used.
        let mut ca = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "textDocument/codeAction",
            "params": {
                "textDocument": { "uri": active_uri },
                "context": {
                    "diagnostics": [{
                        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
                        "message": "orig\n译文"
                    }]
                }
            }
        });
        assert!(interceptor.restore_code_action_diagnostics(&mut ca));

        // Insert 10 more URIs: capacity stays capped at 512 and active URI is preserved!
        for i in 511..521 {
            interceptor.spawn_diagnostics_translation(
                json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/publishDiagnostics",
                    "params": { "uri": format!("file:///tmp/file_{i}.rs"), "diagnostics": [] }
                }),
                tx.clone(),
            );
        }
        assert_eq!(interceptor.diag_states.len(), MAX_TRACKED_DIAG_URIS);
        assert!(interceptor.diag_states.contains_key(active_uri));
        assert!(
            !interceptor
                .diag_states
                .contains_key("file:///tmp/file_0.rs")
        );
    }

    #[test]
    fn clangd_doxygen_tags_stay_on_separate_lines_with_param_names_verbatim() {
        let md = concat!(
            "### function `move`\n\n",
            "provided by `<utility>`\n\n",
            "→ `typename std::remove_reference<int &>::type &&` (aka `int &&`)\n",
            "Parameters:\n",
            "- `int & __t`\n\n",
            "@brief Convert a value to an rvalue.\n",
            "@param __t A thing of arbitrary type.\n",
            "@return The parameter cast to an rvalue-reference to allow moving it.\n",
            "@since C++11\n\n",
            "```cpp\n",
            "// In namespace std\n",
            "template <>\n",
            "constexpr typename std::remove_reference<int &>::type &&move<int &>(int &__t) noexcept\n",
            "```",
        );

        let segments = split_hover_markdown(md, ClangdHeadingMode::KeepVerbatim);
        let doxygen_prefixes: Vec<&str> = segments
            .iter()
            .filter_map(|seg| match seg {
                HoverSegment::Prose { prefix, .. } if prefix.starts_with('@') => {
                    Some(prefix.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            doxygen_prefixes,
            vec!["@brief ", "@param __t ", "@return ", "@since "],
            "each Doxygen tag must be its own segment with tag + param name kept verbatim"
        );

        let all_sentences: Vec<&str> = segments
            .iter()
            .flat_map(|seg| match seg {
                HoverSegment::Prose { sentences, .. } => {
                    sentences.iter().map(String::as_str).collect::<Vec<_>>()
                }
                HoverSegment::Verbatim(_) => Vec::new(),
            })
            .collect();
        let translated_items: Vec<rstrans_engine::pipeline::BatchTranslateItem> = all_sentences
            .iter()
            .map(|s| {
                let text = match *s {
                    "Convert a value to an rvalue." => "将值转换为右值。",
                    "A thing of arbitrary type." => "任意类型的对象。",
                    "The parameter cast to an rvalue-reference to allow moving it." => {
                        "转换为右值引用的参数，以便可以移动它。"
                    }
                    other => other,
                };
                let mut item = batch_item(text);
                item.skipped = text == *s;
                item
            })
            .collect();

        let reassembled = reassemble_hover_markdown(md, &segments, &translated_items)
            .expect("translated clangd hover");
        assert!(
            reassembled.contains("@brief 将值转换为右值。\n\n@param __t 任意类型的对象。\n\n@return 转换为右值引用的参数，以便可以移动它。\n\n@since C++11"),
            "Doxygen tags must remain separated on distinct lines:\n{reassembled}"
        );
    }

    #[test]
    fn clangd_escaped_doxygen_tags_and_hard_breaks_stay_separated() {
        let md = concat!(
            "\\@brief Convert a value to an rvalue.  \n",
            "\\@param \\_\\_t A thing of arbitrary type.  \n",
            "\\@return The parameter cast to an rvalue-reference.  \n",
            "\\@since C++11",
        );
        let segments = split_hover_markdown(md, ClangdHeadingMode::KeepVerbatim);
        let prefixes: Vec<&str> = segments
            .iter()
            .filter_map(|seg| match seg {
                HoverSegment::Prose { prefix, .. } => Some(prefix.as_str()),
                HoverSegment::Verbatim(_) => None,
            })
            .collect();
        assert_eq!(
            prefixes,
            vec!["\\@brief ", "\\@param \\_\\_t ", "\\@return ", "\\@since "]
        );
    }

    #[test]
    fn restore_code_action_diagnostics_falls_back_to_message_on_shifted_range() {
        let interceptor = make_interceptor("http://127.0.0.1:1/v1".to_owned(), 1500);
        interceptor.diag_states.insert(
            "file:///tmp/shifted.rs".to_owned(),
            DiagUriState {
                generation: 1,
                seq: 1,
                cancel: CancellationToken::new(),
                originals: vec![DiagRestoreEntry {
                    range: (10, 0, 10, 5),
                    translated_message: "unused var\n未使用的变量".to_owned(),
                    original_message: "unused var".to_owned(),
                }],
            },
        );
        let mut req = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "textDocument/codeAction",
            "params": {
                "textDocument": { "uri": "file:///tmp/shifted.rs" },
                "context": {
                    "diagnostics": [{
                        "range": { "start": { "line": 12, "character": 0 }, "end": { "line": 12, "character": 5 } },
                        "message": "unused var\n未使用的变量"
                    }]
                }
            }
        });
        assert!(interceptor.restore_code_action_diagnostics(&mut req));
        assert_eq!(
            req["params"]["context"]["diagnostics"][0]["message"],
            "unused var"
        );
    }

    #[test]
    fn register_hover_caps_pending_entries_at_max_pending_hovers() {
        let interceptor = make_interceptor("http://127.0.0.1:1/v1".to_owned(), 1500);
        for i in 0..i64::try_from(MAX_PENDING_HOVERS + 10).expect("fits i64") {
            interceptor.register_hover(RpcId::Num(i));
        }
        assert_eq!(interceptor.hover_cancels.len(), MAX_PENDING_HOVERS);
        assert!(!interceptor.hover_cancels.contains_key(&RpcId::Num(0)));
        assert!(interceptor.hover_cancels.contains_key(&RpcId::Num(
            i64::try_from(MAX_PENDING_HOVERS + 9).expect("fits i64")
        )));
    }

    #[test]
    fn wave4_ref_def_backtick_placeholder_setext_and_cr_regressions() {
        assert_eq!(
            parse_ref_link_def("[Note]: <T> must implement Send."),
            None,
            "prose line starting with [Tag]: must not be misclassified as ref-def"
        );
        assert_eq!(
            parse_ref_link_def("[ok]: https://example.com \"Title\""),
            Some(("ok", "https://example.com")),
            "valid ref-def with quoted title must still parse"
        );

        let unclosed_double = [MaskedLink::Target {
            label: "a `b`".to_owned(),
            target: "https://example.com".to_owned(),
        }];
        let restored = restore_markdown_links("见 ``foo `bar` [a `b`](`LNK0`)", &unclosed_double);
        assert!(
            restored.contains("[a `b`](https://example.com)"),
            "unclosed double-backtick run must not drop link: {restored}"
        );

        let sym_targets = [MaskedLink::Full("`Arc`".to_owned())];
        assert_eq!(
            restore_markdown_links("使用 SYM0`foo` 结束", &sym_targets),
            "使用 `Arc``foo` 结束",
            "adjacent code span backtick must not be stolen by bare SYM0"
        );
        assert_eq!(
            restore_markdown_links("value `1 + SYM0` end", &sym_targets),
            "value `1 + `Arc`` end",
            "closing backtick of enclosing code span must not be stolen by bare SYM0"
        );

        let setext = "Title Line\n===\n\nBody.";
        let segs = split_hover_markdown(setext, ClangdHeadingMode::Translate);
        let reassembled =
            reassemble_hover_markdown(setext, &segs, &[batch_item("标题行"), batch_item("正文。")])
                .expect("reassembled setext");
        assert_eq!(
            reassembled, "标题行\n===\n\n正文。",
            "setext H1 underline must stay attached with single newline"
        );

        let list_bs = split_hover_markdown(
            "- first line\\\\\\\n  second line",
            ClangdHeadingMode::Translate,
        );
        assert_eq!(
            list_bs.len(),
            2,
            "odd backslash run on list item must trigger hard break: {list_bs:?}"
        );

        let cr_only = "Line one.\r\rLine two.";
        let cr_segs = split_hover_markdown(cr_only, ClangdHeadingMode::Translate);
        assert_eq!(
            cr_segs.len(),
            2,
            "standalone CR paragraphs must split cleanly"
        );
    }

    #[test]
    fn new_interceptor_set_workspace_root_isolates_global_zed_settings() {
        let empty_ws = tempfile::tempdir().expect("tempdir");
        let interceptor = ProxyInterceptor::test_with_config(ZedConfig::default(), None);

        interceptor.set_workspace_root(empty_ws.path());
        let active_paths = interceptor
            .config_paths
            .read()
            .expect("config_paths lock")
            .clone()
            .expect("paths initialized");
        assert!(
            active_paths.global_zed_settings.is_none(),
            "ProxyInterceptor::new must never discover host global Zed settings on initialize"
        );

        // By contrast, an interceptor explicitly created with global_zed_settings preserves it.
        let fake_global = empty_ws.path().join("global_settings.json");
        let with_global = ProxyInterceptor::test_with_config(
            ZedConfig::default(),
            Some(ConfigPaths {
                project_standalone: None,
                project_zed_settings: None,
                global_zed_settings: Some(fake_global),
            }),
        );
        with_global.set_workspace_root(empty_ws.path());
        let preserved = with_global
            .config_paths
            .read()
            .expect("config_paths lock")
            .clone()
            .expect("paths initialized");
        assert_eq!(
            preserved.global_zed_settings,
            ConfigPaths::discover(Some(empty_ws.path())).global_zed_settings,
            "explicit global policy should continue discovering global Zed settings"
        );
    }

    #[test]
    fn workspace_switch_to_invalid_config_resets_to_default_while_same_workspace_retains_valid() {
        use rstrans_protocol::config::HoverDisplayMode;

        let proj_a = tempfile::tempdir().expect("proj_a");
        let proj_b = tempfile::tempdir().expect("proj_b");
        let proj_c = tempfile::tempdir().expect("proj_c");
        for dir in [&proj_a, &proj_b, &proj_c] {
            std::fs::create_dir_all(dir.path().join(".zed")).expect("mkdir .zed");
        }
        let cfg_a_path = proj_a.path().join(".zed").join("rstrans.json");
        let valid_a_json = r#"{ "proxy": { "hoverContentMode": "prependAbove" } }"#;
        std::fs::write(&cfg_a_path, valid_a_json).expect("write proj_a");
        std::fs::write(proj_b.path().join(".zed").join("rstrans.json"), "{ invalid")
            .expect("write proj_b");
        std::fs::write(
            proj_c.path().join(".zed").join("rstrans.json"),
            r#"{ "cache": { "ttlDays": 0 } }"#,
        )
        .expect("write proj_c");

        let mut initial_paths = ConfigPaths::discover(Some(proj_a.path()));
        initial_paths.global_zed_settings = None;
        let (cfg_a, _) = load_config_from_paths(&initial_paths).expect("load proj_a");
        let interceptor = ProxyInterceptor::test_with_config(cfg_a, Some(initial_paths));
        assert_eq!(
            interceptor.current_config().proxy.hover_content_mode,
            HoverDisplayMode::PrependAbove
        );

        // Switching to a different workspace with syntax-invalid config resets to defaults.
        interceptor.set_workspace_root(proj_b.path());
        assert_eq!(
            interceptor.current_config().proxy.hover_content_mode,
            ZedConfig::default().proxy.hover_content_mode
        );

        // Switching back to valid workspace restores its config, then semantic error resets too.
        interceptor.set_workspace_root(proj_a.path());
        assert_eq!(
            interceptor.current_config().proxy.hover_content_mode,
            HoverDisplayMode::PrependAbove
        );
        interceptor.set_workspace_root(proj_c.path());
        assert_eq!(
            interceptor.current_config().proxy.hover_content_mode,
            ZedConfig::default().proxy.hover_content_mode
        );

        // Same-workspace didChangeConfiguration with invalid config retains previous valid config.
        interceptor.set_workspace_root(proj_a.path());
        assert_eq!(
            interceptor.current_config().proxy.hover_content_mode,
            HoverDisplayMode::PrependAbove
        );
        std::fs::write(&cfg_a_path, "{ broken mid-edit").expect("corrupt proj_a");
        assert!(!interceptor.reload_config());
        assert_eq!(
            interceptor.current_config().proxy.hover_content_mode,
            HoverDisplayMode::PrependAbove
        );
    }
}
