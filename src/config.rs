//! Configuration model and precedence loader for `rstrans-lsp` on Linux.
//!
//! Precedence (highest to lowest):
//! 1. `<project_root>/.zed/rstrans.json` (project-level standalone file, JSONC supported)
//! 2. `<project_root>/.zed/settings.json` (`lsp.rstrans.settings`, Zed official project settings)
//! 3. `~/.config/zed/settings.json` (`lsp.rstrans.settings`, Zed global settings)
//! 4. Built-in defaults (free Google Translate -> `zh-CN`).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rstrans_protocol::config::{
    CacheConfig, CircuitBreakerConfig, ExtractConfig, HoverDisplayMode, LanguagesConfig,
    NetworkConfig, ProviderConfig, ProviderType, RuntimeConfig,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Global comment contrast rendering mode in Zed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BrowseMode {
    /// Disable global comment contrast (hover translation still works).
    Off,
    /// Show concise end-of-line translations via `textDocument/inlayHint` (`inlayHint/resolve`).
    InlayHint,
    /// Show comment translations via `textDocument/codeLens` (`codeLens/resolve`).
    #[default]
    CodeLens,
    /// Enable both `inlayHint` and `codeLens`.
    Both,
}

impl BrowseMode {
    /// Whether `textDocument/inlayHint` should emit comment hints.
    pub const fn inlay_hint_enabled(self) -> bool {
        matches!(self, Self::InlayHint | Self::Both)
    }

    /// Whether `textDocument/codeLens` should emit comment lenses.
    pub const fn code_lens_enabled(self) -> bool {
        matches!(self, Self::CodeLens | Self::Both)
    }
}

/// Hover translation settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ZedHoverConfig {
    /// Enable hover translation on comments and meaningful strings.
    pub enabled: bool,
    /// Translate comments on hover.
    pub translate_comments: bool,
    /// Translate meaningful string literals on hover.
    pub translate_strings: bool,
    /// How translated hover content is combined with original text.
    pub content_mode: HoverDisplayMode,
}

impl Default for ZedHoverConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            translate_comments: true,
            translate_strings: true,
            content_mode: HoverDisplayMode::Replace,
        }
    }
}

/// Vertical placement of `CodeLens` comment translations relative to the comment block.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CodeLensPosition {
    /// Place the `CodeLens` above the comment block.
    Above,
    /// Place the `CodeLens` on the line directly below the comment block (default).
    #[default]
    Below,
}

/// Layout strategy for multi-line comment `CodeLens` translations.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CodeLensLayout {
    /// Emit one `CodeLens` for the whole comment block (placed according to `codeLensPosition`).
    #[default]
    Block,
    /// Wrap multi-line comment translations and emit one `CodeLens` per comment line.
    PerLine,
}

/// Global comment contrast settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ZedBrowseConfig {
    /// Active contrast display mode (`off` | `inlayHint` | `codeLens` | `both`).
    pub mode: BrowseMode,
    /// Maximum display width (in terminal columns) for summaries (`0` = no truncation).
    pub max_line_width: usize,
    /// Show `CodeLens` on comments that share a line with code.
    pub inline_comment_lens: bool,
    /// Place `CodeLens` translations `above` or `below` (default) each comment block.
    pub code_lens_position: CodeLensPosition,
    /// Multi-line `CodeLens` layout: `block` (single entry, default) or `perLine` (line-by-line).
    pub code_lens_layout: CodeLensLayout,
}

impl Default for ZedBrowseConfig {
    fn default() -> Self {
        Self {
            mode: BrowseMode::CodeLens,
            max_line_width: 80,
            inline_comment_lens: false,
            code_lens_position: CodeLensPosition::Below,
            code_lens_layout: CodeLensLayout::Block,
        }
    }
}

/// Transparent stdio proxy settings (`rstrans-lsp proxy -- <server> [args...]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProxyConfig {
    /// Translate hover documentation returned by the proxied native LSP.
    pub translate_hover: bool,
    /// Translate `textDocument/publishDiagnostics` asynchronously in two phases.
    pub translate_diagnostics: bool,
    /// Hard timeout (ms) for proxy hover translation before falling back to original bytes.
    pub hover_timeout_ms: u64,
    /// Display mode for proxied hover documentation (defaults to appending below original).
    pub hover_content_mode: HoverDisplayMode,
    /// Strip `clangd` heading lines like `### function foo` before translating.
    pub strip_clangd_heading: bool,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            translate_hover: true,
            translate_diagnostics: true,
            hover_timeout_ms: 1500,
            hover_content_mode: HoverDisplayMode::AppendBelow,
            strip_clangd_heading: true,
        }
    }
}

/// Top-level user configuration for `rstrans-lsp` (both standalone LSP and proxy mode).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ZedConfig {
    /// Ordered list of translation providers (first enabled is primary, rest are fallbacks).
    pub providers: Vec<ProviderConfig>,
    /// Source/target language rules.
    pub languages: LanguagesConfig,
    /// Network and proxy configuration.
    pub network: NetworkConfig,
    /// Circuit breaker configuration.
    pub circuit_breaker: CircuitBreakerConfig,
    /// Cache settings.
    pub cache: CacheConfig,
    /// Extraction limits.
    pub extract: ExtractConfig,
    /// Standalone hover settings.
    pub hover: ZedHoverConfig,
    /// Dual-mode global comment contrast settings.
    pub browse: ZedBrowseConfig,
    /// Transparent stdio proxy settings.
    pub proxy: ProxyConfig,
}

impl Default for ZedConfig {
    fn default() -> Self {
        Self {
            providers: vec![default_google_provider()],
            languages: LanguagesConfig {
                source: "auto".to_owned(),
                target: "zh-CN".to_owned(),
                secondary: "en".to_owned(),
                skip_if_target_lang: true,
            },
            network: NetworkConfig::default(),
            circuit_breaker: CircuitBreakerConfig::default(),
            cache: CacheConfig::default(),
            extract: ExtractConfig::default(),
            hover: ZedHoverConfig::default(),
            browse: ZedBrowseConfig::default(),
            proxy: ProxyConfig::default(),
        }
    }
}

fn default_google_provider() -> ProviderConfig {
    ProviderConfig {
        id: "google-free".to_owned(),
        r#type: ProviderType::Google,
        enabled: true,
        mirror: None,
        base_url: None,
        model: None,
        api_key_secret: None,
        api_key_env: None,
        api_key: None,
        rate_limit: None,
        batch: None,
        timeout_ms: Some(15_000),
    }
}

impl ZedConfig {
    /// Convert into a validated [`RuntimeConfig`] for `rstrans-engine` (resolving `apiKeyEnv`).
    ///
    /// # Errors
    /// Returns an error if the resulting [`RuntimeConfig`] fails engine validation.
    pub fn to_runtime_config(&self) -> Result<RuntimeConfig> {
        let mut providers = if self.providers.is_empty() {
            vec![default_google_provider()]
        } else {
            self.providers.clone()
        };

        for provider in &mut providers {
            if provider.api_key.as_deref().is_none_or(str::is_empty)
                && let Some(env_name) = provider.api_key_env.as_deref()
                && let Ok(val) = env::var(env_name)
                && !val.trim().is_empty()
            {
                provider.api_key = Some(val);
            }
        }

        let mut runtime = RuntimeConfig {
            providers,
            languages: self.languages.clone(),
            network: self.network.clone(),
            circuit_breaker: self.circuit_breaker.clone(),
            cache: self.cache.clone(),
            extract: self.extract.clone(),
            ..RuntimeConfig::default()
        };
        runtime.hover.enabled = self.hover.enabled;
        runtime.hover.content_mode = self.hover.content_mode;
        runtime.hover.translate_comments = self.hover.translate_comments;
        runtime.hover.translate_strings = self.hover.translate_strings;
        runtime.browse.enabled = self.browse.mode != BrowseMode::Off;
        runtime.browse.max_line_width = if self.browse.max_line_width == 0 {
            80
        } else {
            self.browse.max_line_width.max(20)
        };
        // Workspace glossary is intentionally disabled in the Linux Zed edition.
        runtime.glossary.enabled = false;
        runtime.glossary.use_builtin_tech_terms = false;
        runtime.glossary.do_not_translate.clear();
        runtime.glossary.terms.clear();

        runtime
            .validate()
            .map_err(|err| anyhow::anyhow!("invalid rstrans config: {err}"))?;
        Ok(runtime)
    }

    /// Parse configuration from a JSON value (e.g. `lsp.rstrans.settings`).
    ///
    /// # Errors
    /// Returns an error if `value` does not conform to the [`ZedConfig`] JSON schema.
    pub fn from_json_value(value: Value) -> Result<Self> {
        if value.is_null() {
            return Ok(Self::default());
        }
        serde_json::from_value(value).context("failed to deserialize rstrans configuration")
    }
}

/// Source from which the active configuration was loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSource {
    /// Loaded from project-level standalone `<project_root>/.zed/rstrans.json`.
    ProjectStandaloneFile(PathBuf),
    /// Loaded from project-level Zed `<project_root>/.zed/settings.json` (`lsp.rstrans.settings`).
    ProjectZedSettingsFile(PathBuf),
    /// Loaded from global Zed `~/.config/zed/settings.json` (`lsp.rstrans.settings`).
    GlobalZedSettingsFile(PathBuf),
    /// Loaded directly from LSP `didChangeConfiguration` / `initializationOptions`.
    LspPayload,
    /// Built-in defaults.
    Default,
}

/// Return the XDG config root on Linux (`$XDG_CONFIG_HOME` or `$HOME/.config`).
pub fn xdg_config_home() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("XDG_CONFIG_HOME")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir));
    }
    env::var_os("HOME").map(|home| PathBuf::from(home).join(".config"))
}

/// Return the XDG cache root on Linux (`$XDG_CACHE_HOME` or `$HOME/.cache`).
pub fn xdg_cache_home() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("XDG_CACHE_HOME")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir));
    }
    env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache"))
}

/// Project-level standalone config path: `<workspace_root>/.zed/rstrans.json`.
pub fn project_standalone_config_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(".zed").join("rstrans.json")
}

/// Project-level Zed settings path: `<workspace_root>/.zed/settings.json`.
pub fn project_zed_settings_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(".zed").join("settings.json")
}

/// Global Zed settings path: `$XDG_CONFIG_HOME/zed/settings.json`.
pub fn global_zed_settings_path() -> Option<PathBuf> {
    xdg_config_home().map(|dir| dir.join("zed").join("settings.json"))
}

/// Shared SQLite cache path: `$XDG_CACHE_HOME/rstrans/cache.sqlite3`.
pub fn default_cache_db_path() -> PathBuf {
    xdg_cache_home()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("rstrans")
        .join("cache.sqlite3")
}

/// Parse a JSONC string (supporting `//`, `/* */` comments and trailing commas) into `serde_json::Value`.
///
/// # Errors
/// Returns an error if `input` contains invalid JSONC syntax.
pub fn parse_jsonc(input: &str) -> Result<Value> {
    let parsed = jsonc_parser::parse_to_serde_value(input, &jsonc_parser::ParseOptions::default())
        .map_err(|err| anyhow::anyhow!("JSONC parse error: {err}"))?;
    Ok(parsed.unwrap_or(Value::Null))
}

/// Explicit candidate paths for deterministic config loading and testing.
#[derive(Debug, Default, Clone)]
pub struct ConfigPaths {
    /// `<project_root>/.zed/rstrans.json`
    pub project_standalone: Option<PathBuf>,
    /// `<project_root>/.zed/settings.json`
    pub project_zed_settings: Option<PathBuf>,
    /// `~/.config/zed/settings.json`
    pub global_zed_settings: Option<PathBuf>,
}

impl ConfigPaths {
    /// Build standard Linux + Zed search paths for an optional `workspace_root`.
    pub fn discover(workspace_root: Option<&Path>) -> Self {
        Self {
            project_standalone: workspace_root.map(project_standalone_config_path),
            project_zed_settings: workspace_root.map(project_zed_settings_path),
            global_zed_settings: global_zed_settings_path(),
        }
    }
}

fn read_standalone_file(path: &Path) -> Result<ZedConfig> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    let value = parse_jsonc(&raw).with_context(|| format!("failed to parse {}", path.display()))?;
    ZedConfig::from_json_value(value)
}

fn read_zed_settings_file(path: &Path) -> Result<Option<ZedConfig>> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    let root = parse_jsonc(&raw).with_context(|| format!("failed to parse {}", path.display()))?;
    match extract_zed_lsp_section(root) {
        Some(section) => Ok(Some(ZedConfig::from_json_value(section)?)),
        None => Ok(None),
    }
}

/// Load configuration using explicit candidate paths in strict precedence order:
/// 1. `<project_root>/.zed/rstrans.json`
/// 2. `<project_root>/.zed/settings.json` (`lsp.rstrans.settings`)
/// 3. `~/.config/zed/settings.json` (`lsp.rstrans.settings`)
/// 4. Built-in defaults.
///
/// # Errors
/// Returns an error if an existing candidate config file cannot be read, parsed as JSONC,
/// or deserialized into [`ZedConfig`].
pub fn load_config_from_paths(paths: &ConfigPaths) -> Result<(ZedConfig, ConfigSource)> {
    if let Some(path) = paths.project_standalone.as_deref()
        && path.is_file()
    {
        return Ok((
            read_standalone_file(path)?,
            ConfigSource::ProjectStandaloneFile(path.to_path_buf()),
        ));
    }

    if let Some(path) = paths.project_zed_settings.as_deref()
        && path.is_file()
        && let Some(cfg) = read_zed_settings_file(path)?
    {
        return Ok((
            cfg,
            ConfigSource::ProjectZedSettingsFile(path.to_path_buf()),
        ));
    }

    if let Some(path) = paths.global_zed_settings.as_deref()
        && path.is_file()
        && let Some(cfg) = read_zed_settings_file(path)?
    {
        return Ok((cfg, ConfigSource::GlobalZedSettingsFile(path.to_path_buf())));
    }

    Ok((ZedConfig::default(), ConfigSource::Default))
}

/// Load configuration for a given workspace root (or current working directory if `None`).
///
/// # Errors
/// Returns an error if an existing discovered config file fails to read, parse, or deserialize.
pub fn load_config_for_workspace(
    workspace_root: Option<&Path>,
) -> Result<(ZedConfig, ConfigSource)> {
    let cwd = workspace_root
        .is_none()
        .then(|| env::current_dir().ok())
        .flatten();
    let effective_root = workspace_root.or(cwd.as_deref());
    load_config_from_paths(&ConfigPaths::discover(effective_root))
}

/// Load configuration from the current working directory + global Zed `settings.json`.
///
/// # Errors
/// Returns an error if an existing discovered config file fails to read, parse, or deserialize.
pub fn load_config() -> Result<(ZedConfig, ConfigSource)> {
    load_config_for_workspace(None)
}

/// Resolve configuration when LSP receives `initialization_options` or `didChangeConfiguration` from Zed:
/// 1. If `<workspace_root>/.zed/rstrans.json` exists, it ALWAYS takes precedence over `settings.json`.
/// 2. Otherwise, if Zed passed non-empty LSP settings (which already merge `.zed/settings.json` +
///    `~/.config/zed/settings.json`), apply that payload.
/// 3. Otherwise, fall back to disk discovery (`project .zed/settings.json` -> `~/.config/zed/settings.json`
///    -> defaults).
///
/// # Errors
/// Returns an error if `.zed/rstrans.json`, `incoming_settings`, or a fallback Zed settings
/// file fails to read, parse, or deserialize into [`ZedConfig`].
pub fn resolve_for_lsp_update(
    workspace_root: Option<&Path>,
    incoming_settings: Value,
) -> Result<(ZedConfig, ConfigSource)> {
    let paths = ConfigPaths::discover(workspace_root);
    if let Some(path) = paths.project_standalone.as_deref()
        && path.is_file()
    {
        return Ok((
            read_standalone_file(path)?,
            ConfigSource::ProjectStandaloneFile(path.to_path_buf()),
        ));
    }

    let payload = unwrap_rstrans_envelope(incoming_settings);
    let has_lsp_payload = match &payload {
        Value::Null => false,
        Value::Object(map) => !map.is_empty(),
        _ => true,
    };
    if has_lsp_payload {
        let cfg = ZedConfig::from_json_value(payload)?;
        return Ok((cfg, ConfigSource::LspPayload));
    }

    load_config_from_paths(&paths)
}

/// Convert a `file://` LSP URI string to a local Linux [`PathBuf`].
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let stripped = uri.strip_prefix("file://")?;
    let raw = stripped
        .strip_prefix("localhost")
        .filter(|rest| rest.starts_with('/'))
        .unwrap_or(stripped);
    if !raw.starts_with('/') {
        return None;
    }
    if !raw.contains('%') {
        return Some(PathBuf::from(raw));
    }
    let mut decoded = Vec::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            decoded.push(byte);
            i += 3;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(decoded).ok().map(PathBuf::from)
}

fn unwrap_rstrans_envelope(mut value: Value) -> Value {
    let is_envelope = value
        .as_object()
        .is_some_and(|map| map.len() == 1 && map.get("rstrans").is_some_and(Value::is_object));
    if is_envelope && let Some(inner) = value.as_object_mut().and_then(|m| m.remove("rstrans")) {
        return inner;
    }
    value
}

fn extract_zed_lsp_section(mut root: Value) -> Option<Value> {
    let rstrans = root
        .as_object_mut()?
        .get_mut("lsp")?
        .as_object_mut()?
        .get_mut("rstrans")?
        .as_object_mut()?;
    rstrans
        .remove("settings")
        .or_else(|| rstrans.remove("initialization_options"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn browse_mode_feature_flags_match_variants() {
        assert!(!BrowseMode::Off.inlay_hint_enabled());
        assert!(!BrowseMode::Off.code_lens_enabled());
        assert!(BrowseMode::InlayHint.inlay_hint_enabled());
        assert!(!BrowseMode::InlayHint.code_lens_enabled());
        assert!(!BrowseMode::CodeLens.inlay_hint_enabled());
        assert!(BrowseMode::CodeLens.code_lens_enabled());
        assert!(BrowseMode::Both.inlay_hint_enabled());
        assert!(BrowseMode::Both.code_lens_enabled());
    }

    #[test]
    fn project_standalone_takes_precedence_over_project_and_global_zed_settings() {
        let dir = tempdir().expect("tempdir");
        let project_zed_dir = dir.path().join("repo").join(".zed");
        fs::create_dir_all(&project_zed_dir).expect("mkdir .zed");

        let proj_standalone = project_zed_dir.join("rstrans.json");
        let proj_settings = project_zed_dir.join("settings.json");
        let global_zed = dir.path().join("global-zed-settings.json");

        fs::write(
            &proj_standalone,
            r#"{
                // project standalone wins
                "languages": { "target": "ja" },
                "browse": { "mode": "codeLens" },
            }"#,
        )
        .expect("write project standalone");
        fs::write(
            &proj_settings,
            r#"{ "lsp": { "rstrans": { "settings": { "languages": { "target": "de" } } } } }"#,
        )
        .expect("write project settings");
        fs::write(
            &global_zed,
            r#"{ "lsp": { "rstrans": { "settings": { "languages": { "target": "zh-CN" } } } } }"#,
        )
        .expect("write global zed");

        let paths = ConfigPaths {
            project_standalone: Some(proj_standalone.clone()),
            project_zed_settings: Some(proj_settings),
            global_zed_settings: Some(global_zed),
        };
        let (cfg, src) = load_config_from_paths(&paths).expect("load");
        assert_eq!(src, ConfigSource::ProjectStandaloneFile(proj_standalone));
        assert_eq!(cfg.languages.target, "ja");
        assert_eq!(cfg.browse.mode, BrowseMode::CodeLens);
    }

    #[test]
    fn falls_back_from_project_zed_settings_to_global_zed_settings_to_default() {
        let dir = tempdir().expect("tempdir");
        let project_zed_dir = dir.path().join("repo").join(".zed");
        fs::create_dir_all(&project_zed_dir).expect("mkdir .zed");

        let proj_settings = project_zed_dir.join("settings.json");
        let global_zed = dir.path().join("global-zed-settings.json");

        fs::write(
            &proj_settings,
            r#"{
                // Project-level Zed JSONC settings
                "lsp": {
                    "rstrans": {
                        "settings": {
                            "languages": { "target": "zh-CN" },
                            "browse": { "mode": "both", "maxLineWidth": 64 },
                            "proxy": { "hoverTimeoutMs": 2500 },
                        }
                    }
                }
            }"#,
        )
        .expect("write project settings");
        fs::write(
            &global_zed,
            r#"{ "lsp": { "rstrans": { "initialization_options": { "languages": { "target": "en" } } } } }"#,
        )
        .expect("write global zed");

        let (cfg, src) = load_config_from_paths(&ConfigPaths {
            project_standalone: Some(project_zed_dir.join("rstrans.json")),
            project_zed_settings: Some(proj_settings.clone()),
            global_zed_settings: Some(global_zed.clone()),
        })
        .expect("load project settings");
        assert_eq!(src, ConfigSource::ProjectZedSettingsFile(proj_settings));
        assert_eq!(cfg.browse.mode, BrowseMode::Both);
        assert_eq!(cfg.browse.max_line_width, 64);
        assert_eq!(cfg.proxy.hover_timeout_ms, 2500);

        let (cfg2, src2) = load_config_from_paths(&ConfigPaths {
            project_standalone: None,
            project_zed_settings: None,
            global_zed_settings: Some(global_zed.clone()),
        })
        .expect("load global");
        assert_eq!(src2, ConfigSource::GlobalZedSettingsFile(global_zed));
        assert_eq!(cfg2.languages.target, "en");

        let (cfg3, src3) = load_config_from_paths(&ConfigPaths::default()).expect("default");
        assert_eq!(src3, ConfigSource::Default);
        assert_eq!(cfg3.browse.mode, BrowseMode::CodeLens);
        assert_eq!(cfg3.browse.code_lens_position, CodeLensPosition::Below);
        assert_eq!(cfg3.browse.code_lens_layout, CodeLensLayout::Block);
        assert!(!cfg3.hover.enabled);
        assert_eq!(cfg3.languages.target, "zh-CN");
    }

    #[test]
    fn lsp_update_prefers_project_standalone_over_zed_payload() {
        let dir = tempdir().expect("tempdir");
        let zed_dir = dir.path().join(".zed");
        fs::create_dir_all(&zed_dir).expect("mkdir .zed");
        let standalone = zed_dir.join("rstrans.json");
        fs::write(&standalone, r#"{ "languages": { "target": "ko" } }"#).expect("write");

        let (cfg, src) = resolve_for_lsp_update(
            Some(dir.path()),
            serde_json::json!({ "languages": { "target": "zh-CN" } }),
        )
        .expect("resolve");
        assert_eq!(src, ConfigSource::ProjectStandaloneFile(standalone));
        assert_eq!(cfg.languages.target, "ko");
    }

    #[test]
    fn lsp_update_uses_payload_when_no_project_standalone_exists() {
        let dir = tempdir().expect("tempdir");
        let (cfg, src) = resolve_for_lsp_update(
            Some(dir.path()),
            serde_json::json!({ "browse": { "mode": "inlayHint" } }),
        )
        .expect("resolve");
        assert_eq!(src, ConfigSource::LspPayload);
        assert_eq!(cfg.browse.mode, BrowseMode::InlayHint);

        // Also supports nested `{"rstrans": {...}}` envelope sent by generic LSP clients.
        let (cfg2, src2) = resolve_for_lsp_update(
            Some(dir.path()),
            serde_json::json!({ "rstrans": { "browse": { "mode": "codeLens" } } }),
        )
        .expect("resolve envelope");
        assert_eq!(src2, ConfigSource::LspPayload);
        assert_eq!(cfg2.browse.mode, BrowseMode::CodeLens);
    }

    #[test]
    fn rejects_malformed_jsonc_with_error() {
        let err = parse_jsonc("{ invalid json").expect_err("must fail");
        assert!(err.to_string().contains("JSONC parse error"));
    }

    #[test]
    fn converts_to_valid_runtime_config_with_glossary_disabled() {
        let mut cfg = ZedConfig::default();
        cfg.providers.clear();
        let runtime = cfg
            .to_runtime_config()
            .expect("valid default runtime config");
        assert_eq!(runtime.providers.len(), 1);
        assert!(!runtime.glossary.enabled);
    }

    #[test]
    fn decodes_percent_encoded_file_uri_and_rejects_non_file_uri() {
        let path = file_uri_to_path("file:///home/user/my%20repo").expect("path");
        assert_eq!(path, PathBuf::from("/home/user/my repo"));
        let localhost = file_uri_to_path("file://localhost/home/user/repo").expect("localhost");
        assert_eq!(localhost, PathBuf::from("/home/user/repo"));
        assert!(file_uri_to_path("file://remote-host/home/user/repo").is_none());
        assert!(file_uri_to_path("https://example.com").is_none());
    }

    #[test]
    fn resolves_api_key_from_env_and_rejects_invalid_provider_url() {
        let mut cfg = ZedConfig {
            providers: vec![ProviderConfig {
                id: "custom-llm".to_owned(),
                r#type: ProviderType::OpenaiCompatible,
                enabled: true,
                mirror: None,
                base_url: Some("https://api.example.com/v1".to_owned()),
                model: Some("gpt-4o-mini".to_owned()),
                api_key_secret: None,
                api_key_env: Some("PATH".to_owned()),
                api_key: None,
                rate_limit: None,
                batch: None,
                timeout_ms: Some(5_000),
            }],
            ..ZedConfig::default()
        };
        // Empty provider id must be rejected by RuntimeConfig::validate().
        cfg.providers[0].id.clear();
        assert!(cfg.to_runtime_config().is_err());

        // Restoring provider id validates and resolves api_key from apiKeyEnv.
        cfg.providers[0].id = "custom-llm".to_owned();
        let rt = cfg
            .to_runtime_config()
            .expect("valid config with env api key");
        assert!(
            rt.providers[0]
                .api_key
                .as_deref()
                .is_some_and(|k| !k.is_empty())
        );
    }

    #[test]
    fn file_uri_to_path_fast_path_localhost_and_utf8_percent_decoding() {
        assert_eq!(
            file_uri_to_path("file:///home/dev/rstrans-zed"),
            Some(PathBuf::from("/home/dev/rstrans-zed"))
        );
        assert_eq!(
            file_uri_to_path("file://localhost/tmp/work"),
            Some(PathBuf::from("/tmp/work"))
        );
        assert_eq!(
            file_uri_to_path("file:///tmp/%E4%B8%AD%E6%96%87/a%20b.rs"),
            Some(PathBuf::from("/tmp/中文/a b.rs"))
        );
        assert_eq!(file_uri_to_path("https://example.com/a"), None);
        assert_eq!(file_uri_to_path("file://relative/path"), None);
    }
}
