# rstrans-zed

[English](README.md) | 简体中文

面向 Linux 平台 [Zed](https://zed.dev/) 编辑器的代码翻译 LSP 与透明 stdio 代理，复用 [woruo03/rstrans](https://github.com/woruo03/rstrans) 的 Rust 翻译核心。

## 工作方式

`rstrans-zed` 包含两个组件，共用同一套配置加载器和 WAL 模式 SQLite 缓存（`$XDG_CACHE_HOME/rstrans/cache.sqlite3`）：

1. **独立 LSP（`rstrans-lsp` + `zed-extension`）**：与原生语言服务器并行运行，翻译源码中的注释和有意义的字符串字面量，并可通过 `inlayHint` 或 `codeLens` 在编辑器里展示全局注释对照。光标停在普通代码符号（函数、类型、变量等）上时返回 `null`，不覆盖 `rust-analyzer`、`clangd`、`gopls` 的原生提示。
2. **透明 stdio 代理（`rstrans-lsp proxy -- <server> [args...]`）**：包裹 `rust-analyzer`、`clangd`、`gopls` 的标准输入输出，原地翻译原生 LSP 返回的符号文档悬停与编译诊断。代理会保留 `rust-analyzer` 的 `actions` 与 `range`，在触发 `textDocument/codeAction` 时把诊断消息还原成原文，保证 Quick Fix 正常匹配，并通过 Linux `PR_SET_PDEATHSIG(SIGKILL)` 避免子进程残留。

## 支持范围

- **独立 LSP（`zed-extension`）**：Rust、C、C++、Go、CMake、Make、TOML、Shell Script、YAML、JSONC、Dockerfile、Python、SQL、Lua。
- **透明 stdio 代理（`rstrans-lsp proxy`）**：针对 `rust-analyzer`（Rust）、`clangd`（C/C++）、`gopls`（Go）做了格式适配与测试。
- **运行环境**：Linux（`x86_64` 或 `aarch64`）、Rust 工具链（`rustup`、`cargo`，MSRV `>= 1.89`，Rust 2024 edition）、Zed。

## 安装

### 1. 编译安装 `rstrans-lsp`

```bash
cd rstrans-zed
cargo install --path .
rstrans-lsp --help
```

`rstrans-lsp` 默认安装到 `~/.cargo/bin/rstrans-lsp`。如果从桌面启动器打开 Zed 时没有继承终端 `PATH`，可在 `settings.json` 的 `lsp.rstrans.binary.path` 中填写绝对路径。

### 2. 安装 Zed 开发扩展

```bash
rustup target add wasm32-wasip2
```

在 Zed 中按 `Ctrl+Shift+P` 打开命令面板，运行 **`zed: install dev extension`**，选择仓库里的 `zed-extension/` 目录。

## 日常使用

### 1. 全局注释对照（`browse.mode`，默认 `"codeLens"`）

先在 `~/.config/zed/settings.json` 打开 Zed 对应的界面开关：

```jsonc
{
  "inlay_hints": { "enabled": true },
  "code_lens": "on"
}
```

然后在 `lsp.rstrans.settings.browse` 中选择展示方式：

- `"codeLens"`（默认）：批量翻译注释并在注释下方（`"below"`，默认）或上方（`"above"`）显示摘要，支持多行逐行换行（`"perLine"`，默认）与整块单条（`"block"`）两种排版；点击后通过 `rstrans.showTranslation` 弹出完整对照卡片。
- `"inlayHint"`：批量翻译当前可见区域的注释，在注释行尾直接显示单行译文（悬停提示含完整译文）。
- `"both"`：同时启用 `inlayHint` 和 `codeLens`。
- `"off"`：关闭全局对照。

上游翻译源触发限流（`429`）时，`codeLens` 与 `inlayHint` 会继续保留并展示已缓存的译文。

### 2. 注释与字符串悬停翻译（`hover.enabled`，默认 `false`）

默认关闭以避免与全局对照重复弹窗。将 `lsp.rstrans.settings.hover.enabled` 设为 `true` 后，鼠标悬停在注释（单行、块注释、文档注释）或有意义的字符串字面量上即可按当前翻译源返回译文（默认使用 Google 免费源翻译为 `zh-CN`）。普通代码标识符仍由原生 LSP 处理。

修改 `settings.json` 中的 `browse.mode` 后，服务端会主动向 Zed 发送 `workspace/inlayHint/refresh` 和 `workspace/codeLens/refresh`，切换模式无需重启语言服务器。

### 3. 透明代理（翻译符号文档与编译诊断）

如需翻译 `rust-analyzer`、`clangd`、`gopls` 的符号悬停文档和编译诊断，在 `~/.config/zed/settings.json`（或项目 `.zed/settings.json`）里把对应 LSP 的 `binary` 改为 `rstrans-lsp proxy`：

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

代理工作机制：

- **无关消息直通**：补全、格式化、跳转定义、语义高亮等非 Hover/诊断消息不经过 JSON 解析，直接透传。
- **Hover 文档翻译**：拆分 Markdown 结构，只翻译说明正文，保留代码块、表格、行内代码与符号链接、引用链接定义、`range` 和 `rust-analyzer` 的 `actions`。耗时超过 `proxy.hoverTimeoutMs`（默认 `500` ms）时先返回原文，后台继续完成翻译并写入缓存，下次悬停可直接命中。
- **诊断两阶段翻译**：原始诊断 `0 ms` 透传，后台批量翻译完成后回推双语诊断；触发 Quick Fix（`textDocument/codeAction`）时自动还原原始英文诊断文本（优先按 `(range, message)` 精确匹配，行号发生偏移时按完整译文消息精确回退）。

### 4. 命令行与内置 LSP 命令

```bash
# 独立 LSP 模式（由 Zed 自动启动）
rstrans-lsp

# 透明 stdio 代理模式（`--` 后的参数原样传给目标 LSP）
rstrans-lsp proxy -- rust-analyzer

# 删除磁盘 SQLite 缓存文件（cache.sqlite3*）
rstrans-lsp clear-cache

# 输出缓存数据库路径
rstrans-lsp cache-path

# 校验配置边界与启用翻译源的构造，并打印当前目录生效的配置摘要
# （常规 LSP/代理启动遇到无效配置时会告警并回退默认值，不阻塞 Zed 启动）
rstrans-lsp check-config
```

内置 LSP `workspace/executeCommand` 命令：`rstrans.showTranslation`、`rstrans.clearCache`、`rstrans.cacheStats`、`rstrans.reloadConfig`。

## 配置说明

### 加载优先级（4 级）

独立 `rstrans-lsp` 和 `rstrans-lsp proxy` 使用同一套配置加载器，按从高到低顺序生效，全部支持 JSONC（`//`、`/* */` 注释与尾逗号）：

| 优先级 | 文件路径 | 配置位置 | 适用范围 |
| :--- | :--- | :--- | :--- |
| **1** | `<project_root>/.zed/rstrans.json` | 根 JSON 对象 | 项目级独立配置，优先级最高（存在时完全覆盖低优先级配置） |
| **2** | `<project_root>/.zed/settings.json` | `lsp.rstrans.settings` | 项目级 Zed 配置（深度合并覆盖第 3 级） |
| **3** | `$XDG_CONFIG_HOME/zed/settings.json`（`~/.config/zed/settings.json`） | `lsp.rstrans.settings` | 全局 Zed 配置 |
| **4** | 内置默认值 | — | Google 免费源，`auto` → `zh-CN` |

> 修改 `settings.json` 时，Zed 会通过 `workspace/didChangeConfiguration` 推送给独立 `rstrans-lsp`（自动刷新 `inlayHint`/`codeLens` 视图）与 `rstrans-lsp proxy`（原地热重载配置）；修改 `.zed/rstrans.json` 或代理启动参数后，可在 Zed 命令面板运行 **`editor: restart language server`**（或执行 `rstrans.reloadConfig`）完成重载。

### 常用配置示例

#### 全局配置（`~/.config/zed/settings.json`）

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

#### 多翻译源配置（DeepSeek / OpenAI 兼容 + Google 免费源兜底）

`providers` 按顺序路由：第一个 `enabled: true` 的翻译源作为主源，主源失败或触发熔断时自动切到下一个启用的翻译源。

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

#### 本地 Ollama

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

> `zed-extension` 会自动继承 Zed 的 worktree shell 环境变量（`worktree.shell_env()`），也可通过 `lsp.rstrans.binary.env` 和 `lsp.rust-analyzer.binary.env` 覆盖或补充额外变量（如 `DEEPSEEK_API_KEY`、`GOOGLE2_API_KEY`、`RUST_LOG=info`）。

## 完整配置项参考

以下为 `ZedConfig` 支持的全部字段；顶层字段均为可选，未填写时使用默认值（在显式配置的 `providers[]` 条目内，`id` 和 `type` 为必填项）。

### 1. `providers[]`（翻译源列表）

未配置或为空数组时，默认创建一个 `id: "google-free"`、`type: "google"` 的免费源；显式配置条目时，`id` 与 `type` 为必填项。

| 字段 | 类型 | 可选值 / 格式 | 默认值 | 作用 |
| :--- | :--- | :--- | :--- | :--- |
| `id` | `string` | 非空唯一字符串 | **必填** | 翻译源标识，用于日志、缓存键和错误提示 |
| `type` | `string` | `"google"` \| `"google2"` \| `"bing"` \| `"openaiCompatible"` | **必填** | 指定翻译后端协议：`google` 为 Google 免费 v1 接口（带 `at` 与 `clients5` 自动回退）；`google2` 为 `translateHtml` v2 接口（**必须配置 `apiKey` 或 `apiKeyEnv`**）；`bing` 为微软免费翻译；`openaiCompatible` 为任意 OpenAI Chat Completions 兼容接口 |
| `enabled` | `bool` | `true` \| `false` | `true` | 是否参与路由；设为 `false` 可保留配置但临时停用 |
| `mirror` | `string \| null` | 域名或 URL | `null` | 网页翻译源的自定义镜像地址，留空使用官方域名 |
| `baseUrl` | `string \| null` | HTTP(S) URL | `null` | `openaiCompatible` 或自定义接口的基础地址（例如 `https://api.deepseek.com/v1`） |
| `model` | `string \| null` | 模型名 | `null` | `openaiCompatible` 请求时传入的模型名称（例如 `deepseek-chat`） |
| `apiKeyEnv` | `string \| null` | 环境变量名 | `null` | 从指定环境变量读取 API Key（推荐，避免在配置文件里明文存密钥；当 `apiKey` 未配置或为空白时生效） |
| `apiKey` | `string \| null` | 密钥字符串 | `null` | 直接填写的 API Key（日志会自动脱敏；非空时优先于 `apiKeyEnv`） |
| `timeoutMs` | `u64 \| null` | 正整数（毫秒，`> 0`） | `null`（继承 `network.timeoutMs`） | 覆盖单个翻译源的 HTTP 请求超时时间 |
| `rateLimit` | `object \| null` | 见下表 | 各源内置默认 | 覆盖单个翻译源的令牌桶限流参数 |
| `batch` | `object \| null` | 见下表 | 各源内置默认 | 覆盖单个翻译源的批量打包上限 |

**`providers[].rateLimit` 子选项**：

| 字段 | 类型 | 允许值 | 默认值 | 作用 |
| :--- | :--- | :--- | :--- | :--- |
| `maxConcurrency` | `usize` | `>= 1` | `2` | 同一翻译源允许的最大并发 HTTP 请求数 |
| `requestsPerSec` | `f64` | 有限正数 `> 0.0` | `4.0` | 令牌桶每秒补充的请求配额 |
| `burst` | `u32` | `>= 1` | `8` | 允许的突发请求峰值数 |

**`providers[].batch` 子选项**：

| 字段 | 类型 | 允许值 | 默认值 | 作用 |
| :--- | :--- | :--- | :--- | :--- |
| `maxItems` | `usize` | `>= 1` | `20` | 单次批量请求最多合并的文本条数 |
| `maxChars` | `usize` | `>= 1` | `4000` | 单次批量请求最多合并的总字符数 |

### 2. `languages`（语言规则）

| 字段 | 类型 | 可选值 / 格式 | 默认值 | 作用 |
| :--- | :--- | :--- | :--- | :--- |
| `source` | `string` | `"auto"` 或不含空白的非空 BCP-47 代码 | `"auto"` | 源语言；`"auto"` 由翻译源自动识别 |
| `target` | `string` | 不含空白的非空语言代码（不能为 `"auto"`） | `"zh-CN"` | 目标翻译语言 |
| `secondary` | `string` | 不含空白的非空语言代码（不能为 `"auto"`） | `"en"` | 次要语言（保留给双向语言规则使用） |
| `skipIfTargetLang` | `bool` | `true` \| `false` | `true` | 原文已判定为目标语言时直接跳过翻译，减少冗余请求与重复展示 |

### 3. `hover`（独立 LSP 注释与字符串悬停）

控制 `rstrans-lsp` 对源码注释和字符串字面量的悬停行为，不影响代理模式下的原生符号文档。

| 字段 | 类型 | 可选值 | 默认值 | 作用 |
| :--- | :--- | :--- | :--- | :--- |
| `enabled` | `bool` | `true` \| `false` | `false` | 总开关；默认关闭，设为 `true` 时悬停注释和字符串返回译文 |
| `translateComments` | `bool` | `true` \| `false` | `true` | 是否在悬停注释时翻译 |
| `translateStrings` | `bool` | `true` \| `false` | `true` | 是否在悬停有意义的字符串字面量时翻译 |
| `contentMode` | `string` | `"replace"` \| `"appendBelow"` \| `"prependAbove"` | `"replace"` | 悬停弹窗排版：`"replace"` 只显示译文；`"appendBelow"` 原文在上、译文在下；`"prependAbove"` 译文在上、原文在下 |

### 4. `browse`（全局注释对照）

控制编辑器内的批量注释对照显示，需配合 Zed 的 `inlay_hints` / `code_lens` 设置使用。

| 字段 | 类型 | 可选值 | 默认值 | 作用 |
| :--- | :--- | :--- | :--- | :--- |
| `mode` | `string` | `"off"` \| `"inlayHint"` \| `"codeLens"` \| `"both"` | `"codeLens"` | 全局对照模式：独立行 CodeLens（默认）、行尾 Inlay Hint、同时开启或关闭 |
| `maxLineWidth` | `usize` | `0`（不限制）或正整数 | `80` | `inlayHint` 截断和 `codeLensLayout: "perLine"` 折行使用的终端显示列宽（CJK 字符按 2 列计）；`CodeLens` 始终完整显示译文，不添加 `…` 截断 |
| `inlineCommentLens` | `bool` | `true` \| `false` | `true` | 是否为与代码同行的行尾注释（如 `let x = 1; // note`）生成 `CodeLens` |
| `codeLensPosition` | `string` | `"above"` \| `"below"` | `"below"` | `CodeLens` 相对注释块的位置：`"below"`（默认）锚定到下一行紧贴注释正下方显示（文件最后一行自动回退）；`"above"` 显示在注释上方 |
| `codeLensLayout` | `string` | `"block"` \| `"perLine"` | `"perLine"` | 多行注释排版策略：`"perLine"`（默认）将译文按行宽折行后逐行显示；`"block"` 整块生成一条 `CodeLens` |

### 5. `proxy`（`rstrans-lsp proxy` 透明代理）

控制包裹 `rust-analyzer`、`clangd`、`gopls` 时的文档与诊断翻译行为。

| 字段 | 类型 | 可选值 | 默认值 | 作用 |
| :--- | :--- | :--- | :--- | :--- |
| `translateHover` | `bool` | `true` \| `false` | `true` | 是否翻译被代理 LSP 返回的符号 Hover 文档 |
| `translateDiagnostics` | `bool` | `true` \| `false` | `true` | 是否对 `textDocument/publishDiagnostics` 启用两阶段异步翻译 |
| `hoverTimeoutMs` | `u64` | 毫秒（运行时最小为 `100`） | `500` | Hover 翻译等待上限；超时后立即返回原文，不阻塞编辑器，同时在后台继续完成翻译并写入缓存 |
| `hoverContentMode` | `string` | `"appendBelow"` \| `"prependAbove"` \| `"replace"` | `"prependAbove"` | 代理 Hover 的排版方式：`"prependAbove"` 译文在前面（上方）、原文在下；`"appendBelow"` 原文在上、译文在下；`"replace"` 仅保留译文 |
| `stripClangdHeading` | `bool` | `true` \| `false` | `true` | 保留 `clangd` 的签名标题行（如 `### function epoll_wait`）不送去翻译，避免函数名被误翻 |

### 6. `network`（网络与代理）

| 字段 | 类型 | 可选值 / 格式 | 默认值 | 作用 |
| :--- | :--- | :--- | :--- | :--- |
| `proxy` | `string \| null` | `http://...` \| `https://...` \| `socks5://...` | `null` | 翻译 HTTP 请求使用的代理地址（调试输出会自动脱敏凭据）；留空时遵循系统代理环境变量 |
| `timeoutMs` | `u64` | 正整数（毫秒，`> 0`） | `15000` | 全局默认 HTTP 请求超时时间（单翻译源未配置 `timeoutMs` 时生效） |

### 7. `cache`（内存与磁盘缓存）

| 字段 | 类型 | 可选值 | 默认值 | 作用 |
| :--- | :--- | :--- | :--- | :--- |
| `enabled` | `bool` | `true` \| `false` | `true` | 是否启用内存 LRU + SQLite 磁盘缓存 |
| `maxMemoryEntries` | `usize` | 非负整数（`0` 表示禁用内存缓存） | `5000` | 单进程内存 LRU 缓存的最大条目数 |
| `maxDiskEntries` | `usize` | 非负整数（`0` 表示禁用磁盘缓存，且不会读取或清空共享 SQLite） | `100000` | SQLite 磁盘缓存（`$XDG_CACHE_HOME/rstrans/cache.sqlite3`）保留的最大条目数 |
| `ttlDays` | `u64` | 正整数（`>= 1`） | `30` | 磁盘缓存条目过期天数，过期后自动重新翻译 |

### 8. `extract`（Tree-sitter 源码提取）

| 字段 | 类型 | 可选值 | 默认值 | 作用 |
| :--- | :--- | :--- | :--- | :--- |
| `maxFileSizeBytes` | `usize` | 字节数（`>= 1024`） | `2097152`（2 MiB） | 超过该大小的文件跳过注释与字符串提取，避免超大生成文件拖慢编辑器 |
| `mergeAdjacentLineComments` | `bool` | `true` \| `false` | `true` | 将连续多行单行注释（如多行 `//` 或 `///`）合并为一个完整段落翻译 |
| `filterTrivialStrings` | `bool` | `true` \| `false` | `true` | 过滤 URL、文件路径、短标识符等无自然语言含义的字符串字面量 |

### 9. `circuitBreaker`（熔断器）

翻译源连续失败或触发风控时自动进入冷却期，避免反复阻塞请求，同时把流量切到备用翻译源。

| 字段 | 类型 | 可选值 | 默认值 | 作用 |
| :--- | :--- | :--- | :--- | :--- |
| `failureThreshold` | `u32` | 正整数（`>= 1`） | `3` | 连续失败达到此次数后打开熔断器 |
| `baseCooldownSecs` | `u64` | 秒（`>= 1`） | `30` | 普通网络/服务端错误熔断的基础冷却时间（指数退避起点） |
| `captchaBaseCooldownSecs` | `u64` | 秒（`>= 1`） | `60` | 遇到验证码或 HTML 质询页时的基础冷却时间 |
| `maxCooldownSecs` | `u64` | 秒（`>= max(baseCooldownSecs, captchaBaseCooldownSecs)`） | `300` | 单次熔断冷却时间的上限 |
| `jitterRatio` | `f64` | `0.0` ~ `0.5` | `0.1` | 冷却时间叠加的随机抖动比例，防止多请求同时重试 |

## 常见问题排查

- **找不到 `rstrans-lsp`**：桌面启动的 Zed 可能没有加载 `~/.bashrc` / `~/.zshrc` 中的 `PATH`。在 `settings.json` 中显式设置 `"lsp": { "rstrans": { "binary": { "path": "/home/YOUR_USER/.cargo/bin/rstrans-lsp" } } }`。
- **Inlay Hint 或 CodeLens 不显示**：确认 Zed 顶层配置包含 `"inlay_hints": { "enabled": true }` 和 `"code_lens": "on"`，并运行 `rstrans-lsp check-config` 检查 `Browse : mode=...` 是否不为 `Off`。
- **`google2` 报错缺少 API Key**：`google2` 需要显式提供 `apiKey` 或 `apiKeyEnv`；免费免密钥请使用 `"type": "google"` 或 `"type": "bing"`。
- **网络超时或无法连接 Google**：在 `network.proxy` 中填写本地代理地址（如 `"http://127.0.0.1:7890"`），或改用 `bing` / `openaiCompatible`。
- **查看运行日志**：在 Zed 命令面板执行 **`dev: open language server logs`**，选择 `rstrans` 或被代理的原生语言服务器；如需更详细输出，在对应 `binary.env` 中添加 `"RUST_LOG": "debug"`。
- **清理缓存**：运行 `rstrans-lsp clear-cache`（或触发 LSP 命令 `rstrans.clearCache`），随后在 Zed 中重启语言服务器以清空内存 LRU。

## 目录结构与 `vendor/`

```text
rstrans-zed/
├── src/             # rstrans-lsp 独立 LSP 与透明 stdio 代理源码
├── tests/           # 端到端 LSP 与代理集成测试
├── vendor/          # 内联自 woruo03/rstrans 的 4 个纯 Rust 核心 crate
└── zed-extension/   # Zed Wasm 扩展（wasm32-wasip2）
```

上游 `woruo03/rstrans` 使用 Git SHA-256 对象格式，当前版本 Cargo 拉取 Git 依赖时会因默认初始化 SHA-1 裸仓库而失败（`mismatched algorithms: client sha1; server sha256`）。因此仓库将 4 个核心 crate（`rstrans-protocol`、`rstrans-cache`、`rstrans-engine`、`rstrans-extract`）内联至 `vendor/`，保证在 Linux 上可直接执行 `cargo install --path .`。

## 开发与测试

```bash
# 全工作区格式化、默认特性编译检查与严格静态检查
cargo fmt --check
cargo check --workspace
cargo clippy --workspace --all-targets --all-features -- -D warnings

# 运行全工作区单元测试、CLI 测试与端到端测试（794 项）
cargo test --workspace

# 生成全工作区文档（无警告）
cargo doc --workspace --no-deps

# 检查、测试（4 项）并构建 Zed Wasm 扩展
cargo clippy --manifest-path zed-extension/Cargo.toml --all-targets -- -W clippy::pedantic -D warnings
cargo test --manifest-path zed-extension/Cargo.toml
cargo build --manifest-path zed-extension/Cargo.toml --target wasm32-wasip2 --release
```

## 开源协议

基于 [Apache License, Version 2.0](LICENSE) 发布。
