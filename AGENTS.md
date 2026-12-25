# rstrans-zed Agent Guidelines

## Workspace Layout & Verification Commands

- Root workspace members (all tracked first-party crates, Rust 2024, MSRV 1.89):
  `.`, `vendor/rstrans-protocol`, `vendor/rstrans-cache`, `vendor/rstrans-engine`, `vendor/rstrans-extract`.
- `zed-extension/` is excluded from the workspace (`exclude = ["zed-extension"]`) and builds separately as a standalone WASM `cdylib`.
- Always run the exact verification suite after code edits:
  - `cargo fmt --check`
  - `cargo check --workspace` (default features — catches `#[cfg(test)]` / `#[cfg(feature = "test-util")]` gating regressions missed by `--all-features`)
  - `cargo clippy --workspace --all-targets --all-features -- -D warnings`
    - Do **NOT** pass `-W clippy::pedantic` manually on the root workspace: it overrides `missing_errors_doc = "allow"` and `must_use_candidate = "allow"` configured in root `Cargo.toml`.
  - `cargo clippy --manifest-path zed-extension/Cargo.toml --all-targets -- -W clippy::pedantic -D warnings`
  - `cargo test --workspace`
  - `cargo doc --workspace --no-deps`

## Strict Project Lints (`Cargo.toml` + `clippy.toml`)

- `max-fn-params-bools = 0`: never add a `bool` parameter to any function; define a small domain enum instead.
- `unsafe_code = "deny"`, `as_conversions = "warn"`, `unwrap_used = "warn"` (allowed in tests only).
  - For `Arc<Concrete>` → `Arc<dyn Trait>` coercion (e.g., `Clock`), bind a local `let clock_dyn: Arc<dyn Trait> = Arc::clone(&clock);` instead of using `as`.
- `allow_attributes = "warn"` and `allow_attributes_without_reason = "warn"`: use `#[expect(lint, reason = "...")]` when suppression is genuinely required.
- Under modern Clippy (`clippy::assert_is_empty`), prefer `assert_eq!(vec, Vec::<T>::new())` or explicit `assert!(..., "message")` in tests instead of bare `assert!(x.is_empty())`.
- `missing_assert_message = "warn"` applies to test helper functions not directly annotated with `#[test]` / `#[tokio::test]`; always include a descriptive message in helper assertions, and keep test functions under `clippy::too_many_lines` (100 lines).

## Deliberate Behaviors (Do NOT "Fix")

- `vendor/rstrans-engine/src/providers/mod.rs` (`provider_config_fingerprint`): intentionally hashes connection/auth/timeout fields for config diffing and cache isolation (`engine_tests.rs`).
- `vendor/rstrans-engine/src/pipeline.rs`: intentionally surfaces `EngineError::Unauthorized401` on the first persistent auth failure before returning `AllProvidersRateLimited` on follow-up (`test_bing_401_refreshes_jwt_once_then_trips_on_second_401`).
- `vendor/rstrans-extract/src/merge.rs`: intentionally marks blank `*` separator lines inside `/** ... */` as `CommentLineRole::Content` so `non_blank_content_lines_from_snapshot` (`src/features/code_lens.rs`) aligns paragraph breaks cleanly.
- `vendor/rstrans-protocol/src/config.rs` (`CacheConfig::ttl_days`): `RuntimeConfig::validate()` intentionally enforces `ttl_days >= 1`; `0` disables TTL expiration only for direct `rstrans-cache` callers and unit tests.
- `vendor/rstrans-cache/src/worker.rs`: keep `CREATE TABLE IF NOT EXISTS history` inside the v0→v1 SQLite schema migration for backward compatibility with existing cache databases, even though the unused Rust `history` API was pruned.
- Pruned `vendor/` scope: do not re-introduce removed legacy `woruo03/rstrans` daemon modules (`rpc.rs`, `naming.rs`, `lsp_clean.rs`, `reflow.rs`) or `ProviderConfig::api_key_secret`.

## Documentation Sync

- Whenever changing `ZedConfig` fields, defaults, or validation bounds, CLI subcommands, `zed-extension` environment behavior, or workspace verification commands, update **both** `README.md` and `README.zh-CN.md` in sync and grep both files for stale removed keys, old defaults, or outdated test counts.

## Default Config & Secrets Guardrails

- **Zero hardcoded credentials**: never embed personal API keys, tokens, or secrets in source files, tests, or built-in defaults.
- **Keyless built-in default provider (`src/config.rs`)**: `default_google_provider()` (used by `ZedConfig::default()` and empty-`providers` fallback in `to_runtime_config()`) must remain the keyless free Google provider (`id: "google-free"`, `r#type: ProviderType::Google`, `api_key: None`, `api_key_env: None`). Keep `ProviderType::Google2` strictly opt-in via user-configured `apiKey` / `apiKeyEnv`.
- **Startup fallback (`src/server.rs`, `src/proxy/mod.rs`)**: `run_stdio` and `run_proxy` must use `load_validated_config_or_default()` so syntax or semantic config errors warn and fall back to defaults rather than aborting LSP/proxy startup; keep `check-config` CLI strict.

## Architecture & Concurrency Invariants

- **Proxy diagnostics ordering (`src/proxy/`)**: Phase-1 `textDocument/publishDiagnostics` passthrough + generation/cancel preparation (`handle_publish_diagnostics`), Phase-2 translated commit, and uplink `textDocument/didClose` cleanup must all serialize under `ProxyInterceptor::diag_commit_lock`. Never hold `diag_commit_lock` across `translate_batch`.
  - In `prepare_diagnostics_translation` (used by `handle_publish_diagnostics` and `#[cfg(test)] spawn_diagnostics_translation`), check `cfg.proxy.translate_diagnostics` before mutating `diag_states`: when disabled, only update already-tracked URIs (never insert or evict untracked URIs); when enabled, mutate atomically via `DashMap::entry` and retain the local `generation` without re-reading after dropping the shard lock.
- **Standalone LSP shutdown ordering (`src/server.rs`)**: in `run_stdio()`, `drop(connection)` and call `rt.shutdown_timeout(...)` **before** `io_threads.join()`, otherwise background tasks holding `connection.sender` clones deadlock exit.
- **Feature snapshots & partial batches (`src/features/`)**:
  - After `.await`, derive line metadata only from the already-held immutable `DocumentSnapshot` (e.g. `non_blank_content_lines_from_snapshot`); never re-read the live mutable `DocumentManager`.
  - Use `engine.translate_batch_partial` in `code_lens` and `inlay_hint` so already-cached translations survive upstream `429` rate limits, and ensure `collect_block_translation` always consumes every `has_batch_item` slot in the block even when an item is `None`.
- **Document lifecycle & `maxFileSizeBytes` (`src/doc.rs`, `src/server.rs`)**:
  - `DocumentManager::open` on oversized content must evict unconditionally via `store.close(&uri)` so lower-version reopens cannot retain stale higher-version snapshots.
  - Config reloads changing `extract.maxFileSizeBytes` (minimum valid value `>= 1024`) must call `DocumentManager::reconcile_max_file_size` without holding `DashMap` guards across `DocStore` calls.
- **Markdown link/symbol masking (`src/proxy/intercept.rs`)**:
  - Expand nested `` `SYM{k}` `` tokens before calling `is_untranslatable_code_label` or `normalize_ref_label`.
  - Guard `!raw_label.contains("`LNK")` before collapsing a link into `MaskedLink::Full`, and never truncate `targets` across live `MaskedLink::Target` entries.
  - In `LinkMasker`, forward-track exact `emitted_code_spans` and `open_brackets` (pruning both on truncation and popping matched `[` when emitting `MaskedLink::Target`). Never rescan `self.out` for unclosed brackets or trailing backtick spans, or an unclosed literal backtick can falsely pair with a synthetic `` `SYM{k}` `` / `` `LNK{k}` `` token.
- **CommonMark & EOL consistency**:
  - Blockquote-scoped fenced code blocks (`HoverSplitter`) track nesting depth via `FenceContext::Blockquote(usize)` and terminate immediately upon exiting that depth of `>` markers.
  - String-literal hovers (`src/features/hover.rs`) use `LineSplitMode::VerbatimLines` to skip soft-newline unwrapping and Doxygen tag parsing.
  - Unclosed fenced code blocks protect to EOF (`vendor/rstrans-engine/src/protect.rs`), and `build_line_specs` protects fences in both `PerLine` and `DoxygenOnly` modes while preserving paragraph breaks via `LineSpec::VerbatimBlank`.
  - Comment extraction (`vendor/rstrans-extract/src/merge.rs`: `finalize_line_group`, `build_block_from_raw`, `split_block_comment_lines`, `join_paragraphs`) must track CommonMark §4.5 fenced code blocks so fence delimiters, blank lines, and symbol-only code lines inside fences stay `CommentLineRole::Content` and are never stripped as decorative banners or collapsed onto one line (keeping block-comment closing `*/` as `DelimiterOnly`).
  - Comment line splitting (`vendor/rstrans-extract/src/merge.rs`) must split on `\r\n`, `\n`, and standalone `\r` consistently with `LineIndex`.
- **Standalone LSP config isolation (`src/server.rs`, `src/config.rs`)**:
  - `ServerState::new` / `new_with_workspace` uses `GlobalSettingsPolicy::Exclude` so embedded/test servers never read host `~/.config/zed/settings.json`; `run_stdio` (`from_shared_cache`) uses `Include`.
  - `ProxyInterceptor::set_workspace_root` (`src/proxy/intercept.rs`) must preserve an existing `global_zed_settings: None` isolation policy on the active `ConfigPaths`.
  - Workspace changes on `initialize` to an unconfigured directory must reset stale initial workspace config to `ZedConfig::default()`.
- **Cache L1/L2 consistency (`vendor/rstrans-cache/`)**:
  - Use `LruCache::sparse` (not eager `LruCache::new`) so large `max_memory_entries` never OOMs on init/resize.
  - On `CacheBackend::Persistent` with `max_disk_entries == 0`, skip `DELETE` in `enforce_max_disk_entries`; enqueue `EnforceMaxDisk` only when the disk limit strictly decreases (`DiskLimitChange::Decreased`).
  - Advance `evicted_up_to_seq` when popping expired L1 entries, and increment `clear_epoch` when disabling cache to prevent stale L1 resurrection.
- **Engine single-flight, borrowed lookups, and provider safety (`vendor/rstrans-engine/`)**:
  - Construct `WaiterGuard` **before** `tokio::spawn` in `SingleFlight::execute` (`dedup.rs`) so early cancellation/drop cancels upstream and evicts the flight.
  - Keep `TranslationStore::get_batch` borrowed (`&[StoreKeyRef<'_>]`), and preserve in-call completed chunks before a later `429` in `translate_batch_partial` (`FlightOutput::RateLimited { completed, .. }`).
  - Validate provider API keys with `HeaderValue::from_str` at construction (`EngineError::Config`), initialize `OpenAiProvider::force_minimal` from `is_reasoning_model(&model)`, and use streaming `serde_json::Deserializer` when extracting prose-wrapped JSON.
- **Document re-extraction (`vendor/rstrans-extract/src/doc_store.rs`)**: preserve `RemergeMode` so same-version edits still apply after `merge_epoch` advances, and reuse `Arc::clone(&entry.strings)` across `reextract_all`.
- **Proxy orphan guard & standalone LSP exit (`src/proxy/mod.rs`, `src/server.rs`)**:
  - In `run_proxy`, capture `parent_pid` before `fork` and check `libc::getppid()` + `libc::_exit(1)` after `PR_SET_PDEATHSIG` in `pre_exec` to close the parent-exit race window.
  - `run_connection` must exit cleanly on direct `Exit::METHOD` without prior `shutdown`, and workspace switches to an invalid config must reset stale config to `ZedConfig::default()`.
- **Zed extension settings & env (`zed-extension/src/lib.rs`)**: seed command `env` from `worktree.shell_env()` before overlaying `binary.env`, trim `binary.path`, and keep `language_server_initialization_options` aligned with `src/config.rs` (`s.settings.or(s.initialization_options)`).
- **CLI E2E test isolation (`tests/cli_e2e.rs`)**: isolate `XDG_CACHE_HOME`, `XDG_CONFIG_HOME`, and `current_dir` to temporary directories when spawning `CARGO_BIN_EXE_rstrans-lsp` so host user configs and caches are never read or modified.
