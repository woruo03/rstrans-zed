# rstrans-zed

English | [简体中文](README.zh-CN.md)

Linux-focused code translation LSP and transparent stdio proxy for [Zed](https://zed.dev/), built on the Rust translation core of [woruo03/rstrans](https://github.com/woruo03/rstrans).

## How It Works

`rstrans-zed` consists of two components sharing one configuration loader and one WAL-mode SQLite cache (`$XDG_CACHE_HOME/rstrans/cache.sqlite3`):

1. **Standalone LSP (`rstrans-lsp` + `zed-extension`)**: Runs alongside native language servers to translate comments and meaningful string literals on hover, and optionally displays file-wide comment translations via `inlayHint` or `codeLens`. Returns `null` on normal code symbols so it does not interfere with `rust-analyzer`, `clangd`, or `gopls`.
2. **Transparent Stdio Proxy (`rstrans-lsp proxy -- <server> [args...]`)**: Wraps `rust-analyzer`, `clangd`, or `gopls` over stdio to translate symbol hover docs and compiler diagnostics in place. Preserves `rust-analyzer` `actions` and `range`, restores original diagnostic messages on `textDocument/codeAction` so Quick Fixes keep working, and uses Linux `PR_SET_PDEATHSIG(SIGKILL)` to prevent orphan child processes.

## Support Matrix

- **Standalone LSP (`zed-extension`)**: Rust, C, C++, Go, CMake, Make, TOML, Shell Script, YAML, JSONC, Dockerfile, Python, SQL, Lua.
- **Transparent Stdio Proxy (`rstrans-lsp proxy`)**: Tested with `rust-analyzer` (Rust), `clangd` (C/C++), and `gopls` (Go).
- **Requirements**: Linux (`x86_64` or `aarch64`), Rust toolchain (`rustup`, `cargo`, MSRV `>= 1.89`, Rust 2024 edition), Zed.

## Installation

### 1. Build and Install `rstrans-lsp`

```bash
cd rstrans-zed
cargo install --path .
rstrans-lsp --help
```

`rstrans-lsp` installs to `~/.cargo/bin/rstrans-lsp`. If desktop-launched Zed does not inherit your shell `PATH`, set the absolute binary path in `lsp.rstrans.binary.path`.

### 2. Install the Zed Dev Extension

```bash
rustup target add wasm32-wasip2
```

In Zed, open the Command Palette (`Ctrl+Shift+P`), run **`zed: install dev extension`**, and select the `zed-extension/` directory.

## Usage

### 1. Global Comment Contrast (`browse.mode`, default `"codeLens"`)

First enable Zed's corresponding UI features in `~/.config/zed/settings.json`:

```jsonc
{
  "inlay_hints": { "enabled": true },
  "code_lens": "on"
}
```

Then configure `lsp.rstrans.settings.browse.mode`:

- `"codeLens"` (default): Batch-translates comments and displays a summary directly below (`"below"`, default) or above (`"above"`) each comment block; supports both multi-line `"perLine"` (default) and single-entry `"block"` layouts. Clicking opens a full translation card via `rstrans.showTranslation`.
- `"inlayHint"`: Batch-translates comments in the visible range and appends a single-line translation hint at the end of each comment (with full Markdown translation in the hover tooltip).
- `"both"`: Enables both `inlayHint` and `codeLens`.
- `"off"`: Disables global comment contrast.

Both `codeLens` and `inlayHint` preserve already-cached translations when upstream providers are rate-limited (`429`).

### 2. Comment & String Hover Translation (`hover.enabled`, default `false`)

Disabled by default so comment contrast does not add duplicate hover popups. Set `lsp.rstrans.settings.hover.enabled` to `true` to translate line comments, block comments, doc comments, and meaningful string literals on hover (defaults to free Google Translate → `zh-CN`). Regular code symbols remain handled by your native LSP.

When you edit `browse.mode` in `settings.json`, the server pushes `workspace/inlayHint/refresh` and `workspace/codeLens/refresh` to Zed so mode switches apply immediately without restarting.

### 3. Transparent LSP Proxy (Symbol Hover Docs & Diagnostics)

To translate symbol hover docs and compiler diagnostics from `rust-analyzer`, `clangd`, or `gopls`, point their `binary` entries in `~/.config/zed/settings.json` (or `<project_root>/.zed/settings.json`) to `rstrans-lsp proxy`:

```jsonc
{
  "lsp": {
    "rust-analyzer": {
      "binary": {
        "path": "/home/YOUR_USER/.cargo/bin/rstrans-lsp",
        "arguments": ["proxy", "--", "rust-analyzer"]
      }
    },
    "clangd": {
      "binary": {
        "path": "/home/YOUR_USER/.cargo/bin/rstrans-lsp",
        "arguments": ["proxy", "--", "clangd", "--background-index"]
      }
    },
    "gopls": {
      "binary": {
        "path": "/home/YOUR_USER/.cargo/bin/rstrans-lsp",
        "arguments": ["proxy", "--", "gopls", "-mode=stdio"]
      }
    }
  }
}
```

Runtime behavior:

- **Zero-parse passthrough**: Unrelated LSP traffic (completion, formatting, go-to-definition, semantic tokens) is forwarded without JSON parsing.
- **Hover docs**: Splits Markdown blocks to translate prose only while preserving fenced/indented code blocks, tables, inline code/symbol links, reference links, `range`, and `rust-analyzer` `actions`. If translation exceeds `proxy.hoverTimeoutMs` (default `500` ms), the original hover is returned immediately while translation completes in the background to warm the cache.
- **Two-phase diagnostics**: Original diagnostics are forwarded in `0 ms`, followed by asynchronous translated updates. On `textDocument/codeAction`, original diagnostic text is restored before forwarding to the native server (matching exact `(range, message)` first and falling back to exact translated message if edits shifted line ranges).

### 4. CLI & Built-In LSP Commands

```bash
# Standalone LSP mode (launched automatically by Zed)
rstrans-lsp

# Transparent stdio proxy (all arguments after `--` go to the target server)
rstrans-lsp proxy -- rust-analyzer

# Remove SQLite disk cache files (cache.sqlite3*)
rstrans-lsp clear-cache

# Print resolved SQLite cache path
rstrans-lsp cache-path

# Validate schema bounds, enabled provider construction, and active config summary
# (normal LSP/proxy startup warns and falls back to defaults on invalid config so Zed still starts)
rstrans-lsp check-config
```

Built-in `workspace/executeCommand` commands: `rstrans.showTranslation`, `rstrans.clearCache`, `rstrans.cacheStats`, `rstrans.reloadConfig`.

## Configuration

### Precedence (4 Tiers)

Both standalone `rstrans-lsp` and `rstrans-lsp proxy` load configuration from highest to lowest priority. All files support JSONC (`//`, `/* */` comments and trailing commas):

| Priority | File Path | Location | Scope |
| :--- | :--- | :--- | :--- |
| **1** | `<project_root>/.zed/rstrans.json` | Root JSON object | Project-level standalone config (overrides lower tiers completely) |
| **2** | `<project_root>/.zed/settings.json` | `lsp.rstrans.settings` | Project-level Zed settings (deep-merged over tier 3) |
| **3** | `$XDG_CONFIG_HOME/zed/settings.json` (`~/.config/zed/settings.json`) | `lsp.rstrans.settings` | Global Zed settings |
| **4** | Built-in defaults | — | Free `google` provider, `auto` → `zh-CN` |

> Edits to `settings.json` are pushed via `workspace/didChangeConfiguration` to both standalone `rstrans-lsp` (triggering an immediate `inlayHint`/`codeLens` refresh) and `rstrans-lsp proxy` (hot-reloading config in place). After editing `.zed/rstrans.json` or proxy launch arguments, run **`editor: restart language server`** in Zed (or invoke `rstrans.reloadConfig`).

### Common Examples

#### Global Settings (`~/.config/zed/settings.json`)

```jsonc
{
  "inlay_hints": { "enabled": true },
  "code_lens": "on",
  "lsp": {
    "rstrans": {
      "binary": {
        "path": "/home/YOUR_USER/.cargo/bin/rstrans-lsp"
      },
      "settings": {
        "languages": {
          "source": "auto",
          "target": "zh-CN",
          "skipIfTargetLang": true
        },
        "hover": {
          "enabled": true,
          "contentMode": "replace"
        },
        "browse": {
          "mode": "codeLens",
          "codeLensPosition": "below",
          "maxLineWidth": 80
        },
        "proxy": {
          "translateHover": true,
          "translateDiagnostics": true,
          "hoverContentMode": "prependAbove",
          "hoverTimeoutMs": 500
        }
      }
    }
  }
}
```

#### Multi-Provider Setup (DeepSeek / OpenAI-Compatible + Google Fallback)

`providers` is evaluated in order: the first entry with `enabled: true` is primary, and later enabled entries serve as fallbacks on failure or circuit-breaker trip.

```jsonc
{
  "providers": [
    {
      "id": "deepseek",
      "type": "openaiCompatible",
      "enabled": true,
      "baseUrl": "https://api.deepseek.com/v1",
      "model": "deepseek-chat",
      "apiKeyEnv": "DEEPSEEK_API_KEY",
      "timeoutMs": 15000
    },
    {
      "id": "google-fallback",
      "type": "google",
      "enabled": true
    }
  ]
}
```

#### Local Ollama

```jsonc
{
  "providers": [
    {
      "id": "ollama-local",
      "type": "openaiCompatible",
      "enabled": true,
      "baseUrl": "http://127.0.0.1:11434/v1",
      "model": "qwen2.5:7b",
      "apiKey": "ollama"
    }
  ]
}
```

> `zed-extension` automatically inherits Zed's worktree shell environment (`worktree.shell_env()`). You can override or supply additional environment variables (such as `DEEPSEEK_API_KEY`, `GOOGLE2_API_KEY`, `RUST_LOG=info`) via `lsp.rstrans.binary.env` and `lsp.rust-analyzer.binary.env`.

## Complete Configuration Reference

All top-level fields in `ZedConfig` are optional and fall back to their defaults when omitted (inside each explicit `providers[]` entry, `id` and `type` are required).

### 1. `providers[]`

When omitted or empty, defaults to a single free Google provider (`id: "google-free"`, `type: "google"`). Inside each explicit entry, `id` and `type` are required.

| Key | Type | Allowed Values / Format | Default | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| `id` | `string` | Non-empty unique string | **Required** | Provider identifier used in logs, cache keys, and error messages |
| `type` | `string` | `"google"` \| `"google2"` \| `"bing"` \| `"openaiCompatible"` | **Required** | Backend protocol: `google` (free v1 with `at`/`clients5` fallback); `google2` (`translateHtml` v2, **requires `apiKey` or `apiKeyEnv`**); `bing` (free Bing Translator); `openaiCompatible` (OpenAI Chat Completions API) |
| `enabled` | `bool` | `true` \| `false` | `true` | Whether this provider participates in routing |
| `mirror` | `string \| null` | Hostname or URL | `null` | Optional custom mirror for web providers |
| `baseUrl` | `string \| null` | HTTP(S) URL | `null` | Base API URL for `openaiCompatible` or custom endpoints |
| `model` | `string \| null` | Model name | `null` | Model identifier sent to `openaiCompatible` endpoints |
| `apiKeyEnv` | `string \| null` | Env var name | `null` | Environment variable holding the API key (recommended; used when `apiKey` is unset or blank) |
| `apiKey` | `string \| null` | Secret string | `null` | Direct API key value (redacted in logs; takes precedence over `apiKeyEnv` when non-empty) |
| `timeoutMs` | `u64 \| null` | Positive integer (ms) (`> 0`) | `null` (inherits `network.timeoutMs`) | Per-provider HTTP timeout override |
| `rateLimit` | `object \| null` | See below | Provider default | Per-provider token-bucket rate limiter override |
| `batch` | `object \| null` | See below | Provider default | Per-provider batching limit override |

**`providers[].rateLimit`**:

| Key | Type | Allowed Values | Default | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| `maxConcurrency` | `usize` | `>= 1` | `2` | Maximum concurrent in-flight HTTP requests per provider |
| `requestsPerSec` | `f64` | Finite `> 0.0` | `4.0` | Token-bucket refill rate per second |
| `burst` | `u32` | `>= 1` | `8` | Maximum burst capacity |

**`providers[].batch`**:

| Key | Type | Allowed Values | Default | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| `maxItems` | `usize` | `>= 1` | `20` | Maximum text items packed into one batch request |
| `maxChars` | `usize` | `>= 1` | `4000` | Maximum combined characters per batch request |

### 2. `languages`

| Key | Type | Allowed Values | Default | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| `source` | `string` | `"auto"` or non-empty BCP-47 code without whitespace | `"auto"` | Source language (`"auto"` enables auto-detection) |
| `target` | `string` | Non-empty language code without whitespace (cannot be `"auto"`) | `"zh-CN"` | Primary target language |
| `secondary` | `string` | Non-empty language code without whitespace (cannot be `"auto"`) | `"en"` | Secondary language reserved for bidirectional rules |
| `skipIfTargetLang` | `bool` | `true` \| `false` | `true` | Skip translating text already detected as the target language |

### 3. `hover` (Standalone Comment & String LSP)

Controls `rstrans-lsp` hover behavior on source comments and string literals (does not affect proxied symbol hover docs).

| Key | Type | Allowed Values | Default | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| `enabled` | `bool` | `true` \| `false` | `false` | Enable or disable standalone comment/string hover |
| `translateComments` | `bool` | `true` \| `false` | `true` | Translate comments on hover |
| `translateStrings` | `bool` | `true` \| `false` | `true` | Translate meaningful string literals on hover |
| `contentMode` | `string` | `"replace"` \| `"appendBelow"` \| `"prependAbove"` | `"replace"` | Popup layout: `"replace"` (translation only), `"appendBelow"` (original above, translation below), `"prependAbove"` (translation above, original below) |

### 4. `browse` (Global Comment Contrast)

| Key | Type | Allowed Values | Default | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| `mode` | `string` | `"off"` \| `"inlayHint"` \| `"codeLens"` \| `"both"` | `"codeLens"` | Global contrast display mode |
| `maxLineWidth` | `usize` | `0` (unlimited) or positive integer | `80` | Max terminal column width for `inlayHint` truncation and `codeLensLayout: "perLine"` wrapping (CJK counts as 2 columns). `CodeLens` always displays the full translation without `…` truncation |
| `inlineCommentLens` | `bool` | `true` \| `false` | `true` | Also emit `CodeLens` for trailing inline comments (`let x = 1; // note`) |
| `codeLensPosition` | `string` | `"above"` \| `"below"` | `"below"` | Place `CodeLens` directly below the comment block (`"below"`, anchored to `end.line + 1` with last-line fallback) or above it (`"above"`) |
| `codeLensLayout` | `string` | `"block"` \| `"perLine"` | `"perLine"` | Multi-line comment layout: `"perLine"` (default) wraps translations across each comment line; `"block"` emits one `CodeLens` per block |

### 5. `proxy` (`rstrans-lsp proxy`)

| Key | Type | Allowed Values | Default | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| `translateHover` | `bool` | `true` \| `false` | `true` | Translate symbol hover documentation from the proxied LSP |
| `translateDiagnostics` | `bool` | `true` \| `false` | `true` | Enable two-phase asynchronous translation for `publishDiagnostics` |
| `hoverTimeoutMs` | `u64` | Milliseconds (clamped to `>= 100`) | `500` | Hard wait limit before returning the original hover while warming the cache in the background |
| `hoverContentMode` | `string` | `"appendBelow"` \| `"prependAbove"` \| `"replace"` | `"prependAbove"` | Proxied hover layout: `"prependAbove"` (translation first), `"appendBelow"` (original first), or `"replace"` (translation only) |
| `stripClangdHeading` | `bool` | `true` \| `false` | `true` | Keep `clangd` signature headings (e.g. `### function epoll_wait`) verbatim instead of translating them |

### 6. `network`

| Key | Type | Allowed Values | Default | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| `proxy` | `string \| null` | `http://...` \| `https://...` \| `socks5://...` | `null` | Optional HTTP/SOCKS5 proxy URL for translation requests (credentials redacted in debug output); when omitted, falls back to system proxy environment variables |
| `timeoutMs` | `u64` | Positive integer (ms) (`> 0`) | `15000` | Default HTTP timeout when a provider does not override `timeoutMs` |

### 7. `cache`

| Key | Type | Allowed Values | Default | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| `enabled` | `bool` | `true` \| `false` | `true` | Enable in-memory LRU and SQLite disk caching |
| `maxMemoryEntries` | `usize` | Non-negative integer (`0` disables L1) | `5000` | Max entries per process in the in-memory LRU cache |
| `maxDiskEntries` | `usize` | Non-negative integer (`0` disables L2 without reading or wiping shared SQLite) | `100000` | Max entries stored in `$XDG_CACHE_HOME/rstrans/cache.sqlite3` |
| `ttlDays` | `u64` | Positive integer (`>= 1`) | `30` | Disk cache expiration in days |

### 8. `extract`

| Key | Type | Allowed Values | Default | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| `maxFileSizeBytes` | `usize` | Bytes (`>= 1024`) | `2097152` (2 MiB) | Skip tree-sitter extraction for files larger than this limit |
| `mergeAdjacentLineComments` | `bool` | `true` \| `false` | `true` | Merge consecutive single-line comments into one logical block |
| `filterTrivialStrings` | `bool` | `true` \| `false` | `true` | Ignore URLs, file paths, and identifier-like strings |

### 9. `circuitBreaker`

| Key | Type | Allowed Values | Default | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| `failureThreshold` | `u32` | Positive integer (`>= 1`) | `3` | Consecutive failures required to open the circuit breaker |
| `baseCooldownSecs` | `u64` | Seconds (`>= 1`) | `30` | Base cooldown after normal network/server failures |
| `captchaBaseCooldownSecs` | `u64` | Seconds (`>= 1`) | `60` | Base cooldown after CAPTCHA or HTML challenge responses |
| `maxCooldownSecs` | `u64` | Seconds (`>= max(baseCooldownSecs, captchaBaseCooldownSecs)`) | `300` | Maximum cooldown cap |
| `jitterRatio` | `f64` | `0.0` – `0.5` | `0.1` | Random jitter fraction applied to cooldown durations |

## Troubleshooting

- **`rstrans-lsp` not found**: Desktop-launched Zed may not read `~/.bashrc` or `~/.zshrc`. Set `"lsp": { "rstrans": { "binary": { "path": "/home/YOUR_USER/.cargo/bin/rstrans-lsp" } } }` explicitly.
- **Inlay hints or CodeLens do not appear**: Verify `"inlay_hints": { "enabled": true }` and `"code_lens": "on"` are set in Zed's `settings.json`, and run `rstrans-lsp check-config` to verify `Browse : mode=...` is not `Off`.
- **`google2` reports missing API key**: `google2` requires an explicit `apiKey` or `apiKeyEnv`. For keyless translation, use `"type": "google"` or `"type": "bing"`.
- **Network timeout / Google unreachable**: Set `network.proxy` (e.g. `"http://127.0.0.1:7890"`), or switch to `bing` / `openaiCompatible`.
- **Inspecting logs**: Run **`dev: open language server logs`** in Zed and select `rstrans` (or the proxied native server). Add `"RUST_LOG": "debug"` under `binary.env` for verbose output.
- **Clearing the cache**: Run `rstrans-lsp clear-cache` (or invoke `rstrans.clearCache`), then restart language servers in Zed to clear in-memory LRU caches.

## Project Layout & `vendor/`

```text
rstrans-zed/
├── src/             # rstrans-lsp standalone LSP & transparent stdio proxy
├── tests/           # End-to-end LSP & proxy integration tests
├── vendor/          # 4 pure-Rust core crates vendored from woruo03/rstrans
└── zed-extension/   # Zed Wasm extension (wasm32-wasip2)
```

Upstream `woruo03/rstrans` uses Git SHA-256 object format, which causes current Cargo versions to fail on Git dependencies (`mismatched algorithms: client sha1; server sha256`). The 4 pure-Rust core crates (`rstrans-protocol`, `rstrans-cache`, `rstrans-engine`, `rstrans-extract`) are vendored under `vendor/` so `cargo install --path .` builds directly on Linux.

## Development & Testing

```bash
# Format, default-feature check, & strict lint across the entire workspace
cargo fmt --check
cargo check --workspace
cargo clippy --workspace --all-targets --all-features -- -D warnings

# Run all workspace unit, CLI, and end-to-end tests (794 tests)
cargo test --workspace

# Generate workspace documentation without warnings
cargo doc --workspace --no-deps

# Lint, test (4 tests), & build the Zed Wasm extension
cargo clippy --manifest-path zed-extension/Cargo.toml --all-targets -- -W clippy::pedantic -D warnings
cargo test --manifest-path zed-extension/Cargo.toml
cargo build --manifest-path zed-extension/Cargo.toml --target wasm32-wasip2 --release
```

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
