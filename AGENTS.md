# rstrans-zed Agent Guidelines

## Workspace Layout & Verification Commands

- Root workspace members (all tracked first-party crates, Rust 2024, MSRV 1.89):
  `.`, `vendor/rstrans-protocol`, `vendor/rstrans-cache`, `vendor/rstrans-engine`, `vendor/rstrans-extract`.
- `zed-extension/` is excluded from the workspace (`exclude = ["zed-extension"]`) and builds separately as a standalone WASM `cdylib`.
- Always run the exact verification suite after code edits:
  - `cargo fmt --check`
  - `cargo clippy --workspace --all-targets --all-features -- -D warnings`
    - Do **NOT** pass `-W clippy::pedantic` manually on the root workspace: it overrides `missing_errors_doc = "allow"` and `must_use_candidate = "allow"` configured in root `Cargo.toml`.
  - `cargo clippy --manifest-path zed-extension/Cargo.toml --all-targets -- -W clippy::pedantic -D warnings`
  - `cargo test --workspace`
  - `cargo doc --workspace --no-deps`

## Strict Project Lints (`Cargo.toml` + `clippy.toml`)

- `max-fn-params-bools = 0`: never add a `bool` parameter to any function; define a small domain enum instead.
- `unsafe_code = "deny"`, `as_conversions = "warn"`, `unwrap_used = "warn"` (allowed in tests only).
- `allow_attributes = "warn"` and `allow_attributes_without_reason = "warn"`: use `#[expect(lint, reason = "...")]` when suppression is genuinely required.
- Under modern Clippy (`clippy::assert_is_empty`), prefer `assert_eq!(vec, Vec::<T>::new())` or explicit `assert!(..., "message")` in tests instead of bare `assert!(x.is_empty())`.

## Deliberate Behaviors (Do NOT "Fix")

- `vendor/rstrans-engine/src/providers/mod.rs` (`provider_config_fingerprint`): intentionally hashes connection/auth/timeout fields for config diffing and cache isolation (`engine_tests.rs`).
- `vendor/rstrans-engine/src/pipeline.rs`: intentionally surfaces `EngineError::Unauthorized401` on the first persistent auth failure before returning `AllProvidersRateLimited` on follow-up (`test_bing_401_refreshes_jwt_once_then_trips_on_second_401`).
- `vendor/rstrans-extract/src/merge.rs`: intentionally marks blank `*` separator lines inside `/** ... */` as `CommentLineRole::Content` so `reflow_translation` aligns blank paragraph lines (`reflow.rs`).

## Default Config & Secrets Guardrails

- **Zero hardcoded credentials**: never embed personal API keys, tokens, or secrets in source files, tests, or built-in defaults.
- **Keyless built-in default provider (`src/config.rs`)**: `default_google_provider()` (used by `ZedConfig::default()` and empty-`providers` fallback in `to_runtime_config()`) must remain the keyless free Google provider (`id: "google-free"`, `r#type: ProviderType::Google`, `api_key: None`, `api_key_env: None`). Keep `ProviderType::Google2` strictly opt-in via user-configured `apiKey` / `apiKeyEnv`.
- **Startup fallback (`src/server.rs`, `src/proxy/mod.rs`)**: `run_stdio` and `run_proxy` must use `load_validated_config_or_default()` so syntax or semantic config errors warn and fall back to defaults rather than aborting LSP/proxy startup; keep `check-config` CLI strict.

## Architecture & Concurrency Invariants

- **Proxy diagnostics ordering (`src/proxy/`)**: Phase-1 `textDocument/publishDiagnostics` passthrough + generation/cancel preparation (`handle_publish_diagnostics`), Phase-2 translated commit, and uplink `textDocument/didClose` cleanup must all serialize under `ProxyInterceptor::diag_commit_lock`. Never hold `diag_commit_lock` across `translate_batch`.
  - In `spawn_diagnostics_translation`, check `cfg.proxy.translate_diagnostics` before mutating `diag_states`: when disabled, only update already-tracked URIs (never insert or evict untracked URIs); when enabled, mutate atomically via `DashMap::entry` and retain the local `generation` without re-reading after dropping the shard lock.
- **Document lifecycle & `maxFileSizeBytes` (`src/doc.rs`, `src/server.rs`)**:
  - `DocumentManager::open` on oversized content must evict unconditionally via `store.close(&uri)` so lower-version reopens cannot retain stale higher-version snapshots.
  - Config reloads changing `extract.maxFileSizeBytes` (minimum valid value `>= 1024`) must call `DocumentManager::reconcile_max_file_size` without holding `DashMap` guards across `DocStore` calls.
- **Markdown link/symbol masking (`src/proxy/intercept.rs`)**:
  - Expand nested `` `SYM{k}` `` tokens before calling `is_untranslatable_code_label` or `normalize_ref_label`.
  - Guard `!raw_label.contains("`LNK")` before collapsing a link into `MaskedLink::Full`, and never truncate `targets` across live `MaskedLink::Target` entries.
  - Never allow `trailing_inline_code_start` to absorb an already-emitted `` `SYM{k}` `` placeholder.
- **CommonMark & EOL consistency**:
  - Blockquote-scoped fenced code blocks (`HoverSplitter`) terminate immediately upon exiting `>` lines.
  - Unclosed fenced code blocks protect to EOF (`vendor/rstrans-engine/src/protect.rs`), and `build_line_specs` protects fences in both `PerLine` and `DoxygenOnly` modes while preserving paragraph breaks via `LineSpec::VerbatimBlank`.
  - Comment extraction (`vendor/rstrans-extract/src/merge.rs`: `finalize_line_group`, `build_block_from_raw`, `split_block_comment_lines`, `join_paragraphs`) must track CommonMark §4.5 fenced code blocks so fence delimiters, blank lines, and symbol-only code lines inside fences stay `CommentLineRole::Content` and are never stripped as decorative banners or collapsed onto one line (keeping block-comment closing `*/` as `DelimiterOnly`).
  - Comment line splitting (`vendor/rstrans-extract/src/merge.rs`) must split on `\r\n`, `\n`, and standalone `\r` consistently with `LineIndex`.
- **Standalone LSP config isolation (`src/server.rs`, `src/config.rs`)**:
  - `ServerState::new` / `new_with_workspace` uses `GlobalSettingsPolicy::Exclude` so embedded/test servers never read host `~/.config/zed/settings.json`; `run_stdio` (`from_shared_cache`) uses `Include`.
  - Workspace changes on `initialize` to an unconfigured directory must reset stale initial workspace config to `ZedConfig::default()`.
