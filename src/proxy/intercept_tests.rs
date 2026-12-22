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

mod markdown_split {
    use super::*;
    use serde_json::json;

    #[test]
    fn keeps_clangd_heading_and_code_verbatim_while_translating_doxygen_prose() {
        let md = "### function `epoll_wait`\n\n---\n\nWaits for events on an epoll instance.\n\n```cpp\nint epoll_wait(int epfd, struct epoll_event *events, int maxevents, int timeout);\n```";
        let segs = split_hover_markdown(md, true);
        let prose: Vec<String> = segs
            .iter()
            .filter_map(|s| match s {
                HoverSegment::Prose { sentences, .. } => Some(sentences.join(" ")),
                HoverSegment::Verbatim(_) => None,
            })
            .collect();
        assert_eq!(prose, vec!["Waits for events on an epoll instance."]);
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
        let segs = split_hover_markdown(md, true);

        let prose_texts: Vec<String> = segs
            .iter()
            .filter_map(|s| match s {
                HoverSegment::Prose { sentences, .. } => Some(sentences.join(" ")),
                HoverSegment::Verbatim(_) => None,
            })
            .collect();
        assert_eq!(prose_texts.len(), 2);
        assert_eq!(prose_texts[0], "Message passing");
        assert_eq!(
            prose_texts[1],
            "The most common form of synchronization in a Tokio program is message passing. Use [`oneshot` channel](`LNK0`)."
        );

        let translated_items = vec![
            batch_item("消息传递"),
            batch_item("Tokio 程序中最常见的同步方式是消息传递。"),
            batch_item("使用 [ `oneshot` 通道 ]( `LNK0` )。"),
        ];

        let reassembled = reassemble_hover_markdown(&segs, &translated_items).expect("reassembled");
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
        let segs = split_hover_markdown(md, true);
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
        let segs = split_hover_markdown(md, true);
        let prose: Vec<String> = segs
            .iter()
            .filter_map(|s| match s {
                HoverSegment::Prose { sentences, .. } => Some(sentences.join(" ")),
                HoverSegment::Verbatim(_) => None,
            })
            .collect();
        assert_eq!(prose, vec!["See [Rust](`LNK0`) with wrap."]);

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
        let segs = split_hover_markdown(&md, true);
        let prose: Vec<String> = segs
            .iter()
            .filter_map(|s| match s {
                HoverSegment::Prose { sentences, .. } => Some(sentences.join(" ")),
                HoverSegment::Verbatim(_) => None,
            })
            .collect();
        assert_eq!(
            prose,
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
        let single_segs = split_hover_markdown(&single_md, true);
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
        let segs = split_hover_markdown(md, true);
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
        let segs = split_hover_markdown(input, true);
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

        let segs = split_hover_markdown(md, true);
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
        let reassembled = reassemble_hover_markdown(&segs, &translated).expect("reassembled");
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

        let segs = split_hover_markdown(md, false);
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
        let reassembled = reassemble_hover_markdown(&segs, &translated).expect("reassembled");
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
}

mod diagnostics_and_hover {
    use super::*;
    use crate::store::CacheStoreAdapter;
    use rstrans_cache::{CacheBackend, TranslationCache};
    use rstrans_protocol::config::{ProviderConfig, ProviderType};
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn make_interceptor(base_url: String, hover_timeout_ms: u64) -> Arc<ProxyInterceptor> {
        let mut cfg = ZedConfig {
            providers: vec![ProviderConfig {
                id: "mock".to_owned(),
                r#type: ProviderType::OpenaiCompatible,
                enabled: true,
                mirror: None,
                base_url: Some(base_url),
                model: Some("test".to_owned()),
                api_key_secret: None,
                api_key_env: None,
                api_key: Some("key".to_owned()),
                rate_limit: None,
                batch: None,
                timeout_ms: Some(5_000),
            }],
            ..ZedConfig::default()
        };
        cfg.proxy.hover_timeout_ms = hover_timeout_ms;
        let rt_cfg = cfg.to_runtime_config().expect("rt cfg");
        let cache =
            TranslationCache::open(CacheBackend::InMemory, rt_cfg.cache.clone()).expect("cache");
        let engine =
            TranslationEngine::new(rt_cfg, Arc::new(CacheStoreAdapter::new(cache))).expect("eng");
        Arc::new(ProxyInterceptor::new(engine, cfg))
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
        let rt_cfg = initial_cfg.to_runtime_config().expect("rt");
        let cache =
            TranslationCache::open(CacheBackend::InMemory, rt_cfg.cache.clone()).expect("cache");
        let engine =
            TranslationEngine::new(rt_cfg, Arc::new(CacheStoreAdapter::new(cache))).expect("eng");
        let interceptor = Arc::new(ProxyInterceptor::with_config_paths(
            engine,
            initial_cfg,
            paths,
        ));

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
        let segs = split_hover_markdown(md, true);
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
}
