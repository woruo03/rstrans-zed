//! Configuration model and precedence loader for `rstrans-lsp` on Linux.
//!
//! Precedence (highest to lowest):
//! 1. `<project_root>/.zed/rstrans.json` (project-level standalone override, JSONC supported;
//!    when present, replaces lower layers completely)
//! 2. `<project_root>/.zed/settings.json` (`lsp.rstrans.settings`, Zed project settings)
//!    deep-merged over tier 3
//! 3. `~/.config/zed/settings.json` (`lsp.rstrans.settings`, Zed global settings)
//! 4. Built-in defaults (free Google Translate -> `zh-CN`).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rstrans_protocol::config::{
    CacheConfig, CircuitBreakerConfig, ExtractConfig, HoverDisplayMode, LanguagesConfig,
    NetworkConfig, ProviderConfig, RuntimeConfig,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Global comment contrast rendering mode in Zed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BrowseMode {
    /// Disable global comment contrast (hover translation still works).
    Off,
    /// Show concise end-of-line translations via `textDocument/inlayHint`.
    InlayHint,
    /// Show comment translations via `textDocument/codeLens`.
    #[default]
    CodeLens,
    /// Enable both `inlayHint` and `codeLens`.
    Both,
}

impl BrowseMode {
    /// Whether `textDocument/inlayHint` should emit comment hints.
    pub(crate) const fn inlay_hint_enabled(self) -> bool {
        matches!(self, Self::InlayHint | Self::Both)
    }

    /// Whether `textDocument/codeLens` should emit comment lenses.
    pub(crate) const fn code_lens_enabled(self) -> bool {
        matches!(self, Self::CodeLens | Self::Both)
    }
}

/// Hover translation settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    Block,
    /// Wrap multi-line comment translations and emit one `CodeLens` per comment line.
    #[default]
    PerLine,
}

/// Global comment contrast settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ZedBrowseConfig {
    /// Active contrast display mode (`off` | `inlayHint` | `codeLens` | `both`).
    pub mode: BrowseMode,
    /// Maximum display width (in terminal columns) for `inlayHint` truncation and
    /// `codeLensLayout: "perLine"` wrapping (`0` = unlimited). `CodeLens` always shows the full
    /// translation without `…` truncation.
    pub max_line_width: usize,
    /// Show `CodeLens` on comments that share a line with code.
    pub inline_comment_lens: bool,
    /// Place `CodeLens` translations `above` or `below` (default) each comment block.
    pub code_lens_position: CodeLensPosition,
    /// Multi-line `CodeLens` layout: `block` (single entry) or `perLine` (line-by-line, default).
    pub code_lens_layout: CodeLensLayout,
}

impl Default for ZedBrowseConfig {
    fn default() -> Self {
        Self {
            mode: BrowseMode::CodeLens,
            max_line_width: 80,
            inline_comment_lens: true,
            code_lens_position: CodeLensPosition::Below,
            code_lens_layout: CodeLensLayout::PerLine,
        }
    }
}

/// Transparent stdio proxy settings (`rstrans-lsp proxy -- <server> [args...]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProxyConfig {
    /// Translate hover documentation returned by the proxied native LSP.
    pub translate_hover: bool,
    /// Translate `textDocument/publishDiagnostics` asynchronously in two phases.
    pub translate_diagnostics: bool,
    /// Hard timeout (ms) for proxy hover translation before falling back to original bytes.
    pub hover_timeout_ms: u64,
    /// Display mode for proxied hover documentation (defaults to prepending above original).
    pub hover_content_mode: HoverDisplayMode,
    /// Strip `clangd` heading lines like `### function foo` before translating.
    pub strip_clangd_heading: bool,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            translate_hover: true,
            translate_diagnostics: true,
            hover_timeout_ms: 500,
            hover_content_mode: HoverDisplayMode::PrependAbove,
            strip_clangd_heading: true,
        }
    }
}

/// Top-level user configuration for `rstrans-lsp` (both standalone LSP and proxy mode).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
            languages: LanguagesConfig::default(),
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
        ..ProviderConfig::default_google()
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
            if let Some(env_name) = provider.api_key_env.as_deref() {
                let trimmed = env_name.trim();
                provider.api_key_env = (!trimmed.is_empty()).then(|| trimmed.to_owned());
            }
            let existing_key = provider
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .map(str::to_owned);
            provider.api_key = existing_key.or_else(|| {
                provider
                    .api_key_env
                    .as_deref()
                    .and_then(|name| env::var(name).ok())
                    .map(|val| val.trim().to_owned())
                    .filter(|val| !val.is_empty())
            });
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
    fn from_json_value(value: Value) -> Result<Self> {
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

impl std::fmt::Display for ConfigSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProjectStandaloneFile(path)
            | Self::ProjectZedSettingsFile(path)
            | Self::GlobalZedSettingsFile(path) => write!(f, "{}", path.display()),
            Self::LspPayload => f.write_str("LSP client configuration"),
            Self::Default => f.write_str("built-in defaults"),
        }
    }
}

fn xdg_dir_from(
    xdg_val: Option<std::ffi::OsString>,
    home_val: Option<std::ffi::OsString>,
    home_subdir: &str,
) -> Option<PathBuf> {
    if let Some(dir) = xdg_val
        && !dir.is_empty()
    {
        let path = PathBuf::from(dir);
        if path.is_absolute() {
            return Some(path);
        }
    }
    home_val
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .map(|home| home.join(home_subdir))
}

/// Return the XDG config root on Linux (`$XDG_CONFIG_HOME` or `$HOME/.config`).
fn xdg_config_home() -> Option<PathBuf> {
    xdg_dir_from(
        env::var_os("XDG_CONFIG_HOME"),
        env::var_os("HOME"),
        ".config",
    )
}

/// Return the XDG cache root on Linux (`$XDG_CACHE_HOME` or `$HOME/.cache`).
fn xdg_cache_home() -> Option<PathBuf> {
    xdg_dir_from(env::var_os("XDG_CACHE_HOME"), env::var_os("HOME"), ".cache")
}

fn fallback_cache_root_from(user_val: Option<&str>, logname_val: Option<&str>) -> PathBuf {
    let user = user_val
        .filter(|u| !u.is_empty())
        .or_else(|| logname_val.filter(|u| !u.is_empty()))
        .filter(|u| {
            u.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
        .unwrap_or("default");
    env::temp_dir().join(format!("rstrans-{user}"))
}

fn fallback_cache_root() -> PathBuf {
    let user = env::var("USER").ok();
    let logname = env::var("LOGNAME").ok();
    fallback_cache_root_from(user.as_deref(), logname.as_deref())
}

/// Project-level standalone config path: `<workspace_root>/.zed/rstrans.json`.
fn project_standalone_config_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(".zed").join("rstrans.json")
}

/// Project-level Zed settings path: `<workspace_root>/.zed/settings.json`.
fn project_zed_settings_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(".zed").join("settings.json")
}

/// Global Zed settings path: `$XDG_CONFIG_HOME/zed/settings.json`.
fn global_zed_settings_path() -> Option<PathBuf> {
    xdg_config_home().map(|dir| dir.join("zed").join("settings.json"))
}

/// Shared SQLite cache path: `$XDG_CACHE_HOME/rstrans/cache.sqlite3`.
pub fn default_cache_db_path() -> PathBuf {
    xdg_cache_home()
        .map_or_else(fallback_cache_root, |dir| dir.join("rstrans"))
        .join("cache.sqlite3")
}

/// Parse a JSONC string (supporting `//`, `/* */` comments, trailing commas, and leading UTF-8 BOM)
/// into `serde_json::Value`.
///
/// # Errors
/// Returns an error if `input` contains invalid JSONC syntax.
fn parse_jsonc(input: &str) -> Result<Value> {
    let input = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let parsed = jsonc_parser::parse_to_serde_value(input, &jsonc_parser::ParseOptions::default())
        .map_err(|err| anyhow::anyhow!("JSONC parse error: {err}"))?;
    Ok(parsed.unwrap_or(Value::Null))
}

/// Explicit candidate paths for deterministic config loading and testing.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ConfigPaths {
    /// `<project_root>/.zed/rstrans.json`
    pub(crate) project_standalone: Option<PathBuf>,
    /// `<project_root>/.zed/settings.json`
    pub(crate) project_zed_settings: Option<PathBuf>,
    /// `~/.config/zed/settings.json`
    pub(crate) global_zed_settings: Option<PathBuf>,
}

impl ConfigPaths {
    /// Build standard Linux + Zed search paths for an optional `workspace_root`.
    pub(crate) fn discover(workspace_root: Option<&Path>) -> Self {
        Self {
            project_standalone: workspace_root.map(project_standalone_config_path),
            project_zed_settings: workspace_root.map(project_zed_settings_path),
            global_zed_settings: global_zed_settings_path(),
        }
    }
}

fn read_jsonc_file(path: &Path) -> Result<Value> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    parse_jsonc(&raw).with_context(|| format!("failed to parse {}", path.display()))
}

fn read_standalone_file(path: &Path) -> Result<ZedConfig> {
    let value = read_jsonc_file(path)?;
    ZedConfig::from_json_value(value)
        .with_context(|| format!("invalid config in {}", path.display()))
}

fn read_zed_settings_section(path: &Path) -> Result<Option<Value>> {
    Ok(extract_zed_lsp_section(read_jsonc_file(path)?))
}

fn read_optional_zed_section(path: Option<&Path>) -> Result<Option<(&Path, Value)>> {
    match path {
        Some(path) if path.is_file() => Ok(read_zed_settings_section(path)?.map(|val| (path, val))),
        _ => Ok(None),
    }
}

fn merge_json_values(base: &mut Value, overlay: Value) {
    match (base, overlay) {
        (Value::Object(base_map), Value::Object(overlay_map)) => {
            for (k, v) in overlay_map {
                match base_map.get_mut(&k) {
                    Some(existing) if existing.is_object() && v.is_object() => {
                        merge_json_values(existing, v);
                    }
                    _ => {
                        base_map.insert(k, v);
                    }
                }
            }
        }
        (dst, src) => *dst = src,
    }
}

fn try_load_project_standalone(paths: &ConfigPaths) -> Result<Option<(ZedConfig, ConfigSource)>> {
    if let Some(path) = paths.project_standalone.as_deref()
        && path.is_file()
    {
        return Ok(Some((
            read_standalone_file(path)?,
            ConfigSource::ProjectStandaloneFile(path.to_path_buf()),
        )));
    }
    Ok(None)
}

/// Load configuration using explicit candidate paths in strict precedence order:
/// 1. `<project_root>/.zed/rstrans.json` (standalone override)
/// 2. Deep-merge of `~/.config/zed/settings.json` <- `<project_root>/.zed/settings.json`
///    (`lsp.rstrans.settings`, matching Zed's project settings merge behavior)
/// 3. Built-in defaults.
///
/// # Errors
/// Returns an error if an existing candidate config file cannot be read, parsed as JSONC,
/// or deserialized into [`ZedConfig`].
pub(crate) fn load_config_from_paths(paths: &ConfigPaths) -> Result<(ZedConfig, ConfigSource)> {
    if let Some(found) = try_load_project_standalone(paths)? {
        return Ok(found);
    }

    load_zed_settings_layers(paths)
}

fn load_zed_settings_layers(paths: &ConfigPaths) -> Result<(ZedConfig, ConfigSource)> {
    let global_layer = read_optional_zed_section(paths.global_zed_settings.as_deref())?;
    let project_layer = read_optional_zed_section(paths.project_zed_settings.as_deref())?;

    match (global_layer, project_layer) {
        (Some((_, mut base)), Some((proj_path, overlay))) => {
            merge_json_values(&mut base, overlay);
            let cfg = ZedConfig::from_json_value(base)
                .with_context(|| format!("invalid merged config with {}", proj_path.display()))?;
            Ok((
                cfg,
                ConfigSource::ProjectZedSettingsFile(proj_path.to_path_buf()),
            ))
        }
        (None, Some((proj_path, val))) => {
            let cfg = ZedConfig::from_json_value(val)
                .with_context(|| format!("invalid config in {}", proj_path.display()))?;
            Ok((
                cfg,
                ConfigSource::ProjectZedSettingsFile(proj_path.to_path_buf()),
            ))
        }
        (Some((global_path, val)), None) => {
            let cfg = ZedConfig::from_json_value(val)
                .with_context(|| format!("invalid config in {}", global_path.display()))?;
            Ok((
                cfg,
                ConfigSource::GlobalZedSettingsFile(global_path.to_path_buf()),
            ))
        }
        (None, None) => Ok((ZedConfig::default(), ConfigSource::Default)),
    }
}

/// Load configuration from the current working directory + global Zed `settings.json`.
///
/// # Errors
/// Returns an error if an existing discovered config file fails to read, parse, or deserialize.
pub fn load_config() -> Result<(ZedConfig, ConfigSource)> {
    load_config_from_paths(&ConfigPaths::discover(env::current_dir().ok().as_deref()))
}

/// Load and semantically validate configuration from explicit paths, logging a warning and
/// falling back to built-in defaults if loading or validation fails.
fn load_validated_config_from_paths_or_default(
    paths: &ConfigPaths,
) -> (ZedConfig, RuntimeConfig, ConfigSource) {
    let loaded = load_config_from_paths(paths).and_then(|(cfg, source)| {
        let runtime_cfg = cfg.to_runtime_config()?;
        Ok((cfg, runtime_cfg, source))
    });
    match loaded {
        Ok(tuple) => tuple,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "invalid or unreadable config, falling back to built-in defaults"
            );
            let default_cfg = ZedConfig::default();
            let default_runtime = default_cfg
                .to_runtime_config()
                .expect("built-in default ZedConfig must always validate");
            (default_cfg, default_runtime, ConfigSource::Default)
        }
    }
}

/// Load and semantically validate configuration from the current working directory + global Zed
/// `settings.json`, falling back to built-in defaults on any load or validation failure.
pub(crate) fn load_validated_config_or_default() -> (ZedConfig, RuntimeConfig, ConfigSource) {
    let paths = ConfigPaths::discover(env::current_dir().ok().as_deref());
    load_validated_config_from_paths_or_default(&paths)
}

/// Resolve configuration using explicit `ConfigPaths` when LSP receives `initialization_options`
/// or `didChangeConfiguration` from Zed:
/// 1. If `<workspace_root>/.zed/rstrans.json` exists, it ALWAYS takes precedence over `settings.json`.
/// 2. Otherwise, if Zed passed non-empty LSP settings (which already merge `.zed/settings.json` +
///    `~/.config/zed/settings.json`), apply that payload.
/// 3. Otherwise, fall back to disk discovery (`project .zed/settings.json` -> global settings if
///    present in `paths` -> defaults).
///
/// # Errors
/// Returns an error if `.zed/rstrans.json`, `incoming_settings`, or a fallback Zed settings
/// file fails to read, parse, or deserialize into [`ZedConfig`].
pub(crate) fn resolve_for_lsp_update_with_paths(
    paths: &ConfigPaths,
    incoming_settings: Value,
) -> Result<(ZedConfig, ConfigSource)> {
    if let Some(found) = try_load_project_standalone(paths)? {
        return Ok(found);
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

    load_zed_settings_layers(paths)
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Convert a `file://` LSP URI string to a local Linux [`PathBuf`].
fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let scheme = uri.get(..7)?;
    if !scheme.eq_ignore_ascii_case("file://") {
        return None;
    }
    let stripped = &uri[7..];
    let with_host = stripped
        .get(..9)
        .filter(|h| h.eq_ignore_ascii_case("localhost"))
        .and_then(|_| stripped.get(9..))
        .filter(|rest| rest.starts_with('/'))
        .unwrap_or(stripped);
    let raw = with_host.split(['?', '#']).next().unwrap_or(with_host);
    if !raw.starts_with('/') {
        return None;
    }
    if !raw.contains('%') {
        if raw.as_bytes().contains(&0) {
            return None;
        }
        return Some(PathBuf::from(raw));
    }
    let mut decoded = Vec::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let byte = if bytes[i] == b'%' {
            let hi = hex_nibble(*bytes.get(i + 1)?)?;
            let lo = hex_nibble(*bytes.get(i + 2)?)?;
            i += 3;
            (hi << 4) | lo
        } else {
            let val = bytes[i];
            i += 1;
            val
        };
        if byte == 0 {
            return None;
        }
        decoded.push(byte);
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        Some(PathBuf::from(std::ffi::OsString::from_vec(decoded)))
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(decoded).ok().map(PathBuf::from)
    }
}

/// Extract the workspace root path from an LSP `initialize` params JSON value.
///
/// Checks all `workspaceFolders` entries for the first valid `file://` URI, then `rootUri`,
/// then non-empty `rootPath`.
pub(crate) fn extract_workspace_root_from_json(params: &Value) -> Option<PathBuf> {
    if let Some(folders) = params.get("workspaceFolders").and_then(Value::as_array)
        && let Some(path) = folders
            .iter()
            .filter_map(|folder| folder.get("uri").and_then(Value::as_str))
            .find_map(file_uri_to_path)
    {
        return Some(path);
    }
    if let Some(path) = params
        .get("rootUri")
        .and_then(Value::as_str)
        .and_then(file_uri_to_path)
    {
        return Some(path);
    }
    params
        .get("rootPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn unwrap_rstrans_envelope(mut value: Value) -> Value {
    let is_envelope = value.as_object().is_some_and(|map| {
        map.len() == 1
            && map
                .get("rstrans")
                .is_some_and(|v| v.is_object() || v.is_null())
    });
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
        .filter(|v| !v.is_null())
        .or_else(|| {
            rstrans
                .remove("initialization_options")
                .filter(|v| !v.is_null())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstrans_protocol::config::ProviderType;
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
        assert_eq!(cfg3.browse.code_lens_layout, CodeLensLayout::PerLine);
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

        let paths = ConfigPaths {
            project_standalone: Some(standalone.clone()),
            project_zed_settings: None,
            global_zed_settings: None,
        };
        let (cfg, src) = resolve_for_lsp_update_with_paths(
            &paths,
            serde_json::json!({ "languages": { "target": "zh-CN" } }),
        )
        .expect("resolve");
        assert_eq!(src, ConfigSource::ProjectStandaloneFile(standalone));
        assert_eq!(cfg.languages.target, "ko");
    }

    #[test]
    fn lsp_update_uses_payload_when_no_project_standalone_exists() {
        let dir = tempdir().expect("tempdir");
        let paths = ConfigPaths {
            project_standalone: Some(project_standalone_config_path(dir.path())),
            project_zed_settings: Some(project_zed_settings_path(dir.path())),
            global_zed_settings: None,
        };
        let (cfg, src) = resolve_for_lsp_update_with_paths(
            &paths,
            serde_json::json!({ "browse": { "mode": "inlayHint" } }),
        )
        .expect("resolve");
        assert_eq!(src, ConfigSource::LspPayload);
        assert_eq!(cfg.browse.mode, BrowseMode::InlayHint);

        // Also supports nested `{"rstrans": {...}}` envelope sent by generic LSP clients.
        let (cfg2, src2) = resolve_for_lsp_update_with_paths(
            &paths,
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
        assert_eq!(
            runtime.providers[0].id, "google-free",
            "empty providers must fall back to google-free"
        );
        assert_eq!(
            runtime.providers[0].r#type,
            ProviderType::Google,
            "empty providers must fall back to free ProviderType::Google"
        );
        assert!(
            runtime.providers[0].api_key.is_none(),
            "default google provider must not embed an API key"
        );
        assert!(
            runtime.providers[0].api_key_env.is_none(),
            "default google provider must not set api_key_env"
        );
        assert!(!runtime.glossary.enabled);
    }

    #[test]
    fn file_uri_to_path_handles_case_query_percent_validation_and_unix_bytes() {
        assert_eq!(
            file_uri_to_path("file:///home/dev/rstrans-zed"),
            Some(PathBuf::from("/home/dev/rstrans-zed")),
            "fast path"
        );
        assert_eq!(
            file_uri_to_path("FILE://LOCALHOST/tmp/work?tab=1#L2"),
            Some(PathBuf::from("/tmp/work")),
            "case-insensitive scheme/localhost with query/fragment stripped"
        );
        assert_eq!(
            file_uri_to_path("file:///home/user/my%20repo"),
            Some(PathBuf::from("/home/user/my repo")),
            "space decoding"
        );
        assert_eq!(
            file_uri_to_path("file:///tmp/%E4%B8%AD%E6%96%87/a%20b.rs"),
            Some(PathBuf::from("/tmp/中文/a b.rs")),
            "utf8 decoding"
        );
        assert!(
            file_uri_to_path("file://remote-host/home/user/repo").is_none(),
            "remote host must be rejected"
        );
        assert!(
            file_uri_to_path("https://example.com").is_none(),
            "non-file scheme must be rejected"
        );
        assert!(
            file_uri_to_path("file://relative/path").is_none(),
            "relative file URI must be rejected"
        );
        assert!(
            file_uri_to_path("file:///tmp/bad%+a.rs").is_none(),
            "signed hex escape %+a must be rejected"
        );
        assert!(
            file_uri_to_path("file:///tmp/nul%00file.rs").is_none(),
            "percent-encoded NUL byte must be rejected"
        );
        assert!(
            file_uri_to_path("file:///tmp/trunc%2").is_none(),
            "truncated percent escape must be rejected"
        );
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let non_utf8 = file_uri_to_path("file:///tmp/bad%FFname").expect("non-utf8 unix path");
            assert_eq!(
                non_utf8.as_os_str().as_bytes(),
                b"/tmp/bad\xffname",
                "unix paths must preserve raw non-UTF-8 bytes"
            );
        }
    }

    #[test]
    fn parses_jsonc_with_leading_utf8_bom() {
        let parsed = parse_jsonc("\u{FEFF}{ /* comment */ \"a\": 1, }").expect("bom jsonc");
        assert_eq!(parsed["a"], 1, "BOM must be stripped before parsing");
    }

    #[test]
    fn default_google_provider_inherits_network_timeout() {
        let cfg = ZedConfig::default();
        assert_eq!(
            cfg.providers.len(),
            1,
            "default config must contain one provider"
        );
        assert_eq!(
            cfg.providers[0].id, "google-free",
            "default provider id must be google-free"
        );
        assert_eq!(
            cfg.providers[0].r#type,
            ProviderType::Google,
            "default provider type must be free ProviderType::Google"
        );
        assert!(
            cfg.providers[0].api_key.is_none(),
            "default provider must not contain a hardcoded API key"
        );
        assert!(
            cfg.providers[0].api_key_env.is_none(),
            "default provider must not set api_key_env"
        );
        assert_eq!(
            cfg.providers[0].timeout_ms, None,
            "default google provider must leave timeout_ms unset so network.timeoutMs applies"
        );
    }

    #[test]
    fn settings_null_falls_back_to_init_options_and_envelope_unwraps_null() {
        let root = serde_json::json!({
            "lsp": {
                "rstrans": {
                    "settings": null,
                    "initialization_options": { "languages": { "target": "fr" } }
                }
            }
        });
        let section = extract_zed_lsp_section(root).expect("fallback to init_options");
        assert_eq!(
            section["languages"]["target"], "fr",
            "must fall back past null settings"
        );

        let dir = tempdir().expect("tempdir");
        let paths = ConfigPaths {
            project_standalone: Some(project_standalone_config_path(dir.path())),
            project_zed_settings: Some(project_zed_settings_path(dir.path())),
            global_zed_settings: None,
        };
        let (cfg, src) =
            resolve_for_lsp_update_with_paths(&paths, serde_json::json!({ "rstrans": null }))
                .expect("null envelope");
        assert_eq!(
            src,
            ConfigSource::Default,
            "rstrans: null must unwrap as empty payload"
        );
        assert_eq!(cfg, ZedConfig::default(), "null envelope yields defaults");
    }

    #[test]
    fn deep_merges_global_and_project_zed_settings() {
        let dir = tempdir().expect("tempdir");
        let global_zed = dir.path().join("global.json");
        let project_zed = dir.path().join("project.json");

        fs::write(
            &global_zed,
            r#"{
                "lsp": {
                    "rstrans": {
                        "settings": {
                            "languages": { "target": "ja", "source": "en" },
                            "hover": { "enabled": true }
                        }
                    }
                }
            }"#,
        )
        .expect("write global");
        fs::write(
            &project_zed,
            r#"{
                "lsp": {
                    "rstrans": {
                        "settings": {
                            "languages": { "target": "de" }
                        }
                    }
                }
            }"#,
        )
        .expect("write project");

        let (cfg, src) = load_config_from_paths(&ConfigPaths {
            project_standalone: None,
            project_zed_settings: Some(project_zed.clone()),
            global_zed_settings: Some(global_zed),
        })
        .expect("merge");
        assert_eq!(
            src,
            ConfigSource::ProjectZedSettingsFile(project_zed),
            "project settings file is reported source"
        );
        assert_eq!(cfg.languages.target, "de", "project overrides target");
        assert_eq!(cfg.languages.source, "en", "global source preserved");
        assert!(cfg.hover.enabled, "global hover.enabled preserved");
    }

    #[test]
    fn xdg_dir_rejects_relative_and_empty_paths() {
        assert_eq!(
            xdg_dir_from(
                Some("relative/path".into()),
                Some("/home/alice".into()),
                ".config"
            ),
            Some(PathBuf::from("/home/alice/.config")),
            "relative XDG path must fall back to HOME"
        );
        assert_eq!(
            xdg_dir_from(Some("".into()), Some("relative/home".into()), ".cache"),
            None,
            "empty XDG and relative HOME must yield None"
        );
        assert_eq!(
            xdg_dir_from(
                Some("/custom/cache".into()),
                Some("/home/alice".into()),
                ".cache"
            ),
            Some(PathBuf::from("/custom/cache")),
            "absolute XDG path wins"
        );
    }

    #[test]
    fn extracts_workspace_root_from_json_with_fallback_across_all_folders() {
        let params = serde_json::json!({
            "workspaceFolders": [
                { "uri": "https://example.com/remote", "name": "remote" },
                { "uri": "file:///home/dev/project%20a", "name": "local" }
            ],
            "rootUri": "file:///home/dev/fallback",
            "rootPath": "/home/dev/legacy"
        });
        assert_eq!(
            extract_workspace_root_from_json(&params),
            Some(PathBuf::from("/home/dev/project a")),
            "must skip non-file workspace folders and pick first file:// entry"
        );

        let fallback_uri = serde_json::json!({
            "workspaceFolders": [{ "uri": "https://example.com/only-remote" }],
            "rootUri": "file:///home/dev/fallback",
            "rootPath": "/home/dev/legacy"
        });
        assert_eq!(
            extract_workspace_root_from_json(&fallback_uri),
            Some(PathBuf::from("/home/dev/fallback")),
            "falls back to rootUri"
        );

        let fallback_path = serde_json::json!({
            "rootPath": "/home/dev/legacy"
        });
        assert_eq!(
            extract_workspace_root_from_json(&fallback_path),
            Some(PathBuf::from("/home/dev/legacy")),
            "falls back to non-empty rootPath"
        );

        let empty_path = serde_json::json!({
            "rootPath": ""
        });
        assert_eq!(
            extract_workspace_root_from_json(&empty_path),
            None,
            "empty rootPath must be ignored"
        );
    }

    #[test]
    fn resolves_trimmed_api_key_from_env_and_rejects_invalid_provider_url() {
        let mut cfg = ZedConfig {
            providers: vec![ProviderConfig {
                id: "custom-llm".to_owned(),
                r#type: ProviderType::OpenaiCompatible,
                enabled: true,
                mirror: None,
                base_url: Some("https://api.example.com/v1".to_owned()),
                model: Some("gpt-4o-mini".to_owned()),
                api_key_env: Some("  PATH  ".to_owned()),
                api_key: Some("   ".to_owned()),
                rate_limit: None,
                batch: None,
                timeout_ms: Some(5_000),
            }],
            ..ZedConfig::default()
        };
        // Empty provider id must be rejected by RuntimeConfig::validate().
        cfg.providers[0].id.clear();
        assert!(
            cfg.to_runtime_config().is_err(),
            "empty provider id must fail validation"
        );

        // Restoring provider id validates, trims apiKeyEnv, and ignores whitespace-only api_key.
        cfg.providers[0].id = "custom-llm".to_owned();
        let rt = cfg
            .to_runtime_config()
            .expect("valid config with env api key");
        assert_eq!(
            rt.providers[0].api_key_env.as_deref(),
            Some("PATH"),
            "api_key_env must be trimmed"
        );
        assert!(
            rt.providers[0]
                .api_key
                .as_deref()
                .is_some_and(|k| !k.is_empty() && k == k.trim()),
            "resolved api_key must be non-empty and trimmed"
        );
    }

    #[test]
    fn load_validated_config_or_default_falls_back_on_semantic_validation_error() {
        let dir = tempdir().expect("tempdir");
        let standalone = dir.path().join("rstrans.json");
        fs::write(&standalone, r#"{ "network": { "timeoutMs": 0 } }"#).expect("write");

        let paths = ConfigPaths {
            project_standalone: Some(standalone),
            project_zed_settings: None,
            global_zed_settings: None,
        };
        assert!(
            load_config_from_paths(&paths).is_ok(),
            "JSON syntax should parse successfully"
        );
        let (cfg, rt_cfg, source) = load_validated_config_from_paths_or_default(&paths);
        assert_eq!(source, ConfigSource::Default);
        assert_eq!(cfg, ZedConfig::default());
        assert_eq!(
            rt_cfg.network.timeout_ms,
            ZedConfig::default().network.timeout_ms
        );
    }

    #[test]
    fn config_source_display_and_syntax_error_fallback() {
        let p = PathBuf::from("/tmp/proj/.zed/rstrans.json");
        assert_eq!(
            ConfigSource::ProjectStandaloneFile(p.clone()).to_string(),
            "/tmp/proj/.zed/rstrans.json"
        );
        assert_eq!(
            ConfigSource::ProjectZedSettingsFile(p.clone()).to_string(),
            "/tmp/proj/.zed/rstrans.json"
        );
        assert_eq!(
            ConfigSource::GlobalZedSettingsFile(p).to_string(),
            "/tmp/proj/.zed/rstrans.json"
        );
        assert_eq!(
            ConfigSource::LspPayload.to_string(),
            "LSP client configuration"
        );
        assert_eq!(ConfigSource::Default.to_string(), "built-in defaults");

        let dir = tempdir().expect("tempdir");
        let broken = dir.path().join("rstrans.json");
        fs::write(&broken, "{ broken").expect("write broken jsonc");
        let paths = ConfigPaths {
            project_standalone: Some(broken),
            project_zed_settings: None,
            global_zed_settings: None,
        };
        let (cfg, _rt, source) = load_validated_config_from_paths_or_default(&paths);
        assert_eq!(source, ConfigSource::Default);
        assert_eq!(cfg, ZedConfig::default());
    }

    #[test]
    fn partial_languages_json_preserves_zh_cn_target_and_en_secondary() {
        let cfg_source: ZedConfig =
            serde_json::from_value(serde_json::json!({ "languages": { "source": "en" } }))
                .expect("deserialize partial languages with source");
        assert_eq!(
            cfg_source.languages.source, "en",
            "explicit source must be preserved"
        );
        assert_eq!(
            cfg_source.languages.target, "zh-CN",
            "omitted target must default to zh-CN"
        );
        assert_eq!(
            cfg_source.languages.secondary, "en",
            "omitted secondary must default to en"
        );
        assert!(
            cfg_source.languages.skip_if_target_lang,
            "omitted skipIfTargetLang must default to true"
        );

        let cfg_empty: ZedConfig = serde_json::from_value(serde_json::json!({ "languages": {} }))
            .expect("deserialize empty languages object");
        assert_eq!(
            cfg_empty.languages,
            LanguagesConfig::default(),
            "empty languages object must match LanguagesConfig::default()"
        );
        assert_eq!(
            cfg_empty.languages.target, "zh-CN",
            "empty languages object must default target to zh-CN"
        );
        assert_eq!(
            cfg_empty.languages.secondary, "en",
            "empty languages object must default secondary to en"
        );

        let cfg_skip: ZedConfig = serde_json::from_value(serde_json::json!({
            "languages": { "skipIfTargetLang": false }
        }))
        .expect("deserialize partial languages with skipIfTargetLang");
        assert_eq!(
            cfg_skip.languages.target, "zh-CN",
            "setting skipIfTargetLang must not flip target"
        );
        assert_eq!(
            cfg_skip.languages.secondary, "en",
            "setting skipIfTargetLang must not flip secondary"
        );
        assert!(
            !cfg_skip.languages.skip_if_target_lang,
            "explicit skipIfTargetLang=false must be preserved"
        );

        let cfg_target: ZedConfig =
            serde_json::from_value(serde_json::json!({ "languages": { "target": "ja" } }))
                .expect("deserialize partial languages with target");
        assert_eq!(
            cfg_target.languages.target, "ja",
            "explicit target must be preserved"
        );
        assert_eq!(
            cfg_target.languages.secondary, "en",
            "setting target must keep secondary default as en"
        );
    }

    #[test]
    fn project_standalone_replaces_lower_tiers_without_inheriting_fields() {
        let dir = tempdir().expect("tempdir");
        let zed_dir = dir.path().join(".zed");
        fs::create_dir_all(&zed_dir).expect("mkdir .zed");
        let standalone = zed_dir.join("rstrans.json");
        let proj_zed = zed_dir.join("settings.json");
        let global_zed = dir.path().join("global.json");

        fs::write(
            &global_zed,
            r#"{
                "lsp": { "rstrans": { "settings": {
                    "languages": { "source": "en", "target": "ja" },
                    "hover": { "enabled": true },
                    "proxy": { "hoverTimeoutMs": 2200 }
                } } }
            }"#,
        )
        .expect("write global");
        fs::write(
            &proj_zed,
            r#"{
                "lsp": { "rstrans": { "settings": {
                    "browse": { "maxLineWidth": 42, "inlineCommentLens": false }
                } } }
            }"#,
        )
        .expect("write project");
        fs::write(&standalone, r#"{ "languages": { "target": "ko" } }"#).expect("write standalone");

        let paths = ConfigPaths {
            project_standalone: Some(standalone.clone()),
            project_zed_settings: Some(proj_zed),
            global_zed_settings: Some(global_zed),
        };
        let (cfg, src) = load_config_from_paths(&paths).expect("load tier 1");
        assert_eq!(src, ConfigSource::ProjectStandaloneFile(standalone));
        assert_eq!(cfg.languages.target, "ko");
        assert_eq!(
            cfg.languages.source, "auto",
            "tier 1 must not inherit languages.source from tier 3"
        );
        assert!(
            !cfg.hover.enabled,
            "tier 1 must not inherit hover.enabled from tier 3"
        );
        assert_eq!(
            cfg.browse.max_line_width,
            ZedBrowseConfig::default().max_line_width,
            "tier 1 must not inherit browse.maxLineWidth from tier 2"
        );
        assert_eq!(
            cfg.proxy.hover_timeout_ms,
            ProxyConfig::default().hover_timeout_ms,
            "tier 1 must not inherit proxy.hoverTimeoutMs from tier 3"
        );
    }

    #[test]
    fn deep_merge_replaces_arrays_and_merges_nested_objects_across_tiers() {
        let dir = tempdir().expect("tempdir");
        let global_zed = dir.path().join("global.json");
        let project_zed = dir.path().join("project.json");

        fs::write(
            &global_zed,
            r#"{
                "lsp": { "rstrans": { "settings": {
                    "providers": [
                        { "id": "p1", "type": "google" },
                        { "id": "p2", "type": "bing" }
                    ],
                    "hover": { "enabled": true, "translateComments": false },
                    "browse": { "maxLineWidth": 60, "inlineCommentLens": false },
                    "proxy": { "translateHover": false, "hoverTimeoutMs": 1200 }
                } } }
            }"#,
        )
        .expect("write global");
        fs::write(
            &project_zed,
            r#"{
                "lsp": { "rstrans": { "settings": {
                    "providers": [{ "id": "p3", "type": "bing" }],
                    "hover": { "translateStrings": false },
                    "browse": { "codeLensPosition": "above" },
                    "proxy": { "stripClangdHeading": false }
                } } }
            }"#,
        )
        .expect("write project");

        let (cfg, src) = load_config_from_paths(&ConfigPaths {
            project_standalone: None,
            project_zed_settings: Some(project_zed.clone()),
            global_zed_settings: Some(global_zed),
        })
        .expect("load merged");
        assert_eq!(src, ConfigSource::ProjectZedSettingsFile(project_zed));
        assert_eq!(
            cfg.providers.len(),
            1,
            "arrays must be replaced rather than concatenated"
        );
        assert_eq!(cfg.providers[0].id, "p3");
        assert!(cfg.hover.enabled, "global hover.enabled preserved");
        assert!(
            !cfg.hover.translate_comments,
            "global hover.translateComments preserved"
        );
        assert!(
            !cfg.hover.translate_strings,
            "project hover.translateStrings applied"
        );
        assert_eq!(cfg.browse.max_line_width, 60);
        assert!(!cfg.browse.inline_comment_lens);
        assert_eq!(cfg.browse.code_lens_position, CodeLensPosition::Above);
        assert!(!cfg.proxy.translate_hover);
        assert_eq!(cfg.proxy.hover_timeout_ms, 1200);
        assert!(!cfg.proxy.strip_clangd_heading);
    }

    #[test]
    fn merge_json_values_handles_nested_objects_scalars_and_arrays() {
        let mut base = serde_json::json!({
            "a": { "x": 1, "y": { "k": "old", "keep": true } },
            "arr": [1, 2],
            "obj_to_scalar": { "nested": 1 },
            "scalar_to_obj": 5
        });
        let overlay = serde_json::json!({
            "a": { "y": { "k": "new" }, "z": 3 },
            "arr": [9],
            "obj_to_scalar": "flat",
            "scalar_to_obj": { "promoted": true }
        });
        merge_json_values(&mut base, overlay);
        assert_eq!(base["a"]["x"], 1);
        assert_eq!(base["a"]["y"]["k"], "new");
        assert_eq!(base["a"]["y"]["keep"], true);
        assert_eq!(base["a"]["z"], 3);
        assert_eq!(base["arr"], serde_json::json!([9]));
        assert_eq!(base["obj_to_scalar"], "flat");
        assert_eq!(base["scalar_to_obj"]["promoted"], true);
    }

    #[test]
    fn zed_settings_section_precedence_and_files_without_rstrans_key() {
        let both = serde_json::json!({
            "lsp": { "rstrans": {
                "settings": { "languages": { "target": "ja" } },
                "initialization_options": { "languages": { "target": "fr" } }
            } }
        });
        let extracted = extract_zed_lsp_section(both).expect("settings wins");
        assert_eq!(
            extracted["languages"]["target"], "ja",
            "settings must take precedence over initialization_options"
        );

        let both_null = serde_json::json!({
            "lsp": { "rstrans": { "settings": null, "initialization_options": null } }
        });
        assert!(
            extract_zed_lsp_section(both_null).is_none(),
            "null settings and null initialization_options must yield None"
        );

        let dir = tempdir().expect("tempdir");
        let proj_zed = dir.path().join("project-settings.json");
        let global_zed = dir.path().join("global-settings.json");
        fs::write(
            &proj_zed,
            r#"{ "theme": "One Dark", "lsp": { "rust-analyzer": { "binary": {} } } }"#,
        )
        .expect("write unrelated project settings");
        fs::write(
            &global_zed,
            r#"{ "lsp": { "rstrans": { "settings": { "languages": { "target": "es" } } } } }"#,
        )
        .expect("write global settings");

        let (cfg, src) = load_config_from_paths(&ConfigPaths {
            project_standalone: None,
            project_zed_settings: Some(proj_zed),
            global_zed_settings: Some(global_zed.clone()),
        })
        .expect("fall back to global when project lacks lsp.rstrans");
        assert_eq!(src, ConfigSource::GlobalZedSettingsFile(global_zed));
        assert_eq!(cfg.languages.target, "es");
    }

    #[test]
    fn invalid_zed_settings_fail_strict_loader_and_fallback_in_safe_loader() {
        let dir = tempdir().expect("tempdir");
        let proj_zed = dir.path().join("project.json");
        let global_zed = dir.path().join("global.json");

        // Broken global settings syntax.
        fs::write(&global_zed, "{ broken global").expect("write broken global");
        let global_paths = ConfigPaths {
            project_standalone: None,
            project_zed_settings: None,
            global_zed_settings: Some(global_zed.clone()),
        };
        assert!(
            load_config_from_paths(&global_paths).is_err(),
            "strict loader must reject broken global settings"
        );
        let (cfg, _rt, src) = load_validated_config_from_paths_or_default(&global_paths);
        assert_eq!(src, ConfigSource::Default);
        assert_eq!(cfg, ZedConfig::default());

        // Valid global, schema-invalid project settings.
        fs::write(
            &global_zed,
            r#"{ "lsp": { "rstrans": { "settings": { "hover": { "enabled": true } } } } }"#,
        )
        .expect("write valid global");
        fs::write(
            &proj_zed,
            r#"{ "lsp": { "rstrans": { "settings": { "browse": { "mode": "invalidMode" } } } } }"#,
        )
        .expect("write schema-invalid project");
        let merged_paths = ConfigPaths {
            project_standalone: None,
            project_zed_settings: Some(proj_zed.clone()),
            global_zed_settings: Some(global_zed.clone()),
        };
        assert!(
            load_config_from_paths(&merged_paths).is_err(),
            "strict loader must reject invalid enum variant"
        );
        let (cfg2, _rt2, src2) = load_validated_config_from_paths_or_default(&merged_paths);
        assert_eq!(src2, ConfigSource::Default);
        assert_eq!(cfg2, ZedConfig::default());

        // Tier 1 standalone short-circuits even when tier 2 & 3 files are broken.
        let standalone = dir.path().join("rstrans.json");
        fs::write(&standalone, r#"{ "languages": { "target": "fr" } }"#).expect("write standalone");
        let (cfg3, src3) = load_config_from_paths(&ConfigPaths {
            project_standalone: Some(standalone.clone()),
            project_zed_settings: Some(proj_zed),
            global_zed_settings: Some(global_zed),
        })
        .expect("tier 1 must ignore broken lower tiers");
        assert_eq!(src3, ConfigSource::ProjectStandaloneFile(standalone));
        assert_eq!(cfg3.languages.target, "fr");
    }

    #[test]
    fn to_runtime_config_api_key_precedence_and_whitespace_normalization() {
        let cfg = ZedConfig {
            providers: vec![
                ProviderConfig {
                    id: "explicit-wins".to_owned(),
                    r#type: ProviderType::OpenaiCompatible,
                    enabled: true,
                    mirror: None,
                    base_url: Some("https://api.example.com/v1".to_owned()),
                    model: Some("gpt-4o-mini".to_owned()),
                    api_key_env: Some("PATH".to_owned()),
                    api_key: Some("  dummy-explicit-key  ".to_owned()),
                    rate_limit: None,
                    batch: None,
                    timeout_ms: Some(3_000),
                },
                ProviderConfig {
                    id: "unset-env".to_owned(),
                    r#type: ProviderType::OpenaiCompatible,
                    enabled: true,
                    mirror: None,
                    base_url: Some("https://api.example.com/v1".to_owned()),
                    model: Some("gpt-4o-mini".to_owned()),
                    api_key_env: Some("RSTRANS_UNSET_TEST_KEY_999999".to_owned()),
                    api_key: None,
                    rate_limit: None,
                    batch: None,
                    timeout_ms: None,
                },
                ProviderConfig {
                    id: "blank-env-name".to_owned(),
                    r#type: ProviderType::Bing,
                    enabled: true,
                    mirror: None,
                    base_url: None,
                    model: None,
                    api_key_env: Some("   ".to_owned()),
                    api_key: None,
                    rate_limit: None,
                    batch: None,
                    timeout_ms: None,
                },
            ],
            ..ZedConfig::default()
        };

        let rt = cfg.to_runtime_config().expect("valid runtime config");
        assert_eq!(rt.providers.len(), 3, "provider order and count preserved");
        assert_eq!(
            rt.providers[0].api_key.as_deref(),
            Some("dummy-explicit-key"),
            "trimmed explicit apiKey must take precedence over apiKeyEnv"
        );
        assert_eq!(
            rt.providers[1].api_key, None,
            "unset apiKeyEnv must leave api_key as None"
        );
        assert_eq!(
            rt.providers[2].api_key_env, None,
            "whitespace-only apiKeyEnv must normalize to None"
        );
        assert!(!rt.glossary.enabled);
        assert!(!rt.glossary.use_builtin_tech_terms);
        assert_eq!(rt.glossary.do_not_translate, Vec::<String>::new());
        assert!(
            rt.glossary.terms.is_empty(),
            "glossary terms must be empty in Zed edition"
        );
    }

    #[test]
    fn to_runtime_config_enforces_validation_boundaries() {
        let mut cfg = ZedConfig::default();
        cfg.extract.max_file_size_bytes = 1023;
        assert!(
            cfg.to_runtime_config().is_err(),
            "maxFileSizeBytes=1023 must be rejected"
        );
        cfg.extract.max_file_size_bytes = 1024;
        assert!(
            cfg.to_runtime_config().is_ok(),
            "maxFileSizeBytes=1024 must be accepted"
        );

        cfg.cache.ttl_days = 0;
        assert!(
            cfg.to_runtime_config().is_err(),
            "cache.ttlDays=0 must be rejected"
        );
        cfg.cache.ttl_days = 1;
        assert!(
            cfg.to_runtime_config().is_ok(),
            "cache.ttlDays=1 must be accepted"
        );

        cfg.network.timeout_ms = 0;
        assert!(
            cfg.to_runtime_config().is_err(),
            "network.timeoutMs=0 must be rejected"
        );
        cfg.network.timeout_ms = 1;
        assert!(
            cfg.to_runtime_config().is_ok(),
            "network.timeoutMs=1 must be accepted"
        );

        cfg.languages.target = "auto".to_owned();
        assert!(
            cfg.to_runtime_config().is_err(),
            "languages.target=auto must be rejected"
        );
        cfg.languages.target = "zh-CN".to_owned();

        cfg.circuit_breaker.failure_threshold = 0;
        assert!(
            cfg.to_runtime_config().is_err(),
            "circuitBreaker.failureThreshold=0 must be rejected"
        );
        cfg.circuit_breaker.failure_threshold = 1;
        cfg.circuit_breaker.jitter_ratio = 0.51;
        assert!(
            cfg.to_runtime_config().is_err(),
            "circuitBreaker.jitterRatio > 0.5 must be rejected"
        );
        cfg.circuit_breaker.jitter_ratio = 0.5;
        assert!(
            cfg.to_runtime_config().is_ok(),
            "circuitBreaker.jitterRatio == 0.5 must be accepted"
        );
    }

    #[test]
    fn hover_browse_and_proxy_defaults_and_serde_round_trip() {
        let cfg = ZedConfig::default();
        assert!(!cfg.hover.enabled);
        assert!(cfg.hover.translate_comments);
        assert!(cfg.hover.translate_strings);
        assert_eq!(cfg.hover.content_mode, HoverDisplayMode::Replace);

        assert_eq!(cfg.browse.mode, BrowseMode::CodeLens);
        assert_eq!(cfg.browse.max_line_width, 80);
        assert!(cfg.browse.inline_comment_lens);
        assert_eq!(cfg.browse.code_lens_position, CodeLensPosition::Below);
        assert_eq!(cfg.browse.code_lens_layout, CodeLensLayout::PerLine);

        assert!(cfg.proxy.translate_hover);
        assert!(cfg.proxy.translate_diagnostics);
        assert_eq!(cfg.proxy.hover_timeout_ms, 500);
        assert_eq!(cfg.proxy.hover_content_mode, HoverDisplayMode::PrependAbove);
        assert!(cfg.proxy.strip_clangd_heading);

        // Partial JSON fills omitted fields from defaults.
        let partial: ZedConfig = serde_json::from_value(serde_json::json!({
            "hover": { "enabled": true, "contentMode": "appendBelow" },
            "browse": { "mode": "both", "codeLensPosition": "above", "codeLensLayout": "block" },
            "proxy": { "translateDiagnostics": false, "hoverContentMode": "replace" }
        }))
        .expect("partial config deserialize");
        assert!(partial.hover.enabled);
        assert!(partial.hover.translate_comments);
        assert!(partial.hover.translate_strings);
        assert_eq!(partial.hover.content_mode, HoverDisplayMode::AppendBelow);
        assert_eq!(partial.browse.mode, BrowseMode::Both);
        assert_eq!(partial.browse.max_line_width, 80);
        assert_eq!(partial.browse.code_lens_position, CodeLensPosition::Above);
        assert_eq!(partial.browse.code_lens_layout, CodeLensLayout::Block);
        assert!(partial.proxy.translate_hover);
        assert!(!partial.proxy.translate_diagnostics);
        assert_eq!(partial.proxy.hover_timeout_ms, 500);
        assert_eq!(partial.proxy.hover_content_mode, HoverDisplayMode::Replace);
        assert!(partial.proxy.strip_clangd_heading);

        // Full round-trip serialization preserves equality.
        let encoded = serde_json::to_value(&partial).expect("serialize");
        let decoded: ZedConfig = serde_json::from_value(encoded).expect("deserialize");
        assert_eq!(decoded, partial);
    }

    #[test]
    fn lsp_update_resolution_handles_empty_payload_envelopes_and_non_objects() {
        let dir = tempdir().expect("tempdir");
        let proj_zed = dir.path().join("proj-settings.json");
        let global_zed = dir.path().join("global-settings.json");
        fs::write(
            &global_zed,
            r#"{ "lsp": { "rstrans": { "settings": { "hover": { "enabled": true } } } } }"#,
        )
        .expect("write global");
        fs::write(
            &proj_zed,
            r#"{ "lsp": { "rstrans": { "settings": { "languages": { "target": "ja" } } } } }"#,
        )
        .expect("write project");

        let paths = ConfigPaths {
            project_standalone: None,
            project_zed_settings: Some(proj_zed.clone()),
            global_zed_settings: Some(global_zed),
        };

        // Empty object and empty rstrans envelope both fall back to disk Zed settings layers.
        for empty_payload in [
            serde_json::json!({}),
            Value::Null,
            serde_json::json!({ "rstrans": {} }),
        ] {
            let (cfg, src) =
                resolve_for_lsp_update_with_paths(&paths, empty_payload).expect("fallback");
            assert_eq!(src, ConfigSource::ProjectZedSettingsFile(proj_zed.clone()));
            assert_eq!(cfg.languages.target, "ja");
            assert!(cfg.hover.enabled);
        }

        // Non-object payloads are rejected instead of silently ignored.
        assert!(
            resolve_for_lsp_update_with_paths(&paths, serde_json::json!(42)).is_err(),
            "numeric payload must fail deserialization"
        );
        assert!(
            resolve_for_lsp_update_with_paths(&paths, serde_json::json!(["bad"])).is_err(),
            "array payload must fail deserialization"
        );

        // Comment-only standalone file parses as Null -> default config from standalone source.
        let comment_only = dir.path().join("rstrans.json");
        fs::write(&comment_only, "// only a comment\n").expect("write comment-only");
        let (cfg_c, src_c) = load_config_from_paths(&ConfigPaths {
            project_standalone: Some(comment_only.clone()),
            project_zed_settings: Some(proj_zed),
            global_zed_settings: None,
        })
        .expect("comment-only standalone");
        assert_eq!(src_c, ConfigSource::ProjectStandaloneFile(comment_only));
        assert_eq!(cfg_c, ZedConfig::default());
    }

    #[test]
    fn config_paths_discover_and_uri_and_xdg_edge_cases() {
        let root = Path::new("/tmp/workspace");
        let discovered = ConfigPaths::discover(Some(root));
        assert_eq!(
            discovered.project_standalone,
            Some(PathBuf::from("/tmp/workspace/.zed/rstrans.json"))
        );
        assert_eq!(
            discovered.project_zed_settings,
            Some(PathBuf::from("/tmp/workspace/.zed/settings.json"))
        );
        let none_ws = ConfigPaths::discover(None);
        assert_eq!(none_ws.project_standalone, None);
        assert_eq!(none_ws.project_zed_settings, None);

        assert_eq!(file_uri_to_path("file://"), None);
        assert_eq!(file_uri_to_path("file://localhost"), None);
        assert_eq!(file_uri_to_path("file:///tmp/a\0b"), None);
        assert_eq!(file_uri_to_path("file:///tmp/bad%GG.rs"), None);
        assert_eq!(
            file_uri_to_path("file:///tmp/%2a%2A%2f?q=1#frag"),
            Some(PathBuf::from("/tmp/**/")),
            "uppercase and lowercase hex escapes must decode cleanly"
        );

        assert_eq!(
            extract_workspace_root_from_json(&serde_json::json!({
                "workspaceFolders": [],
                "rootUri": "https://not-a-file-uri",
                "rootPath": "/tmp/from-root-path"
            })),
            Some(PathBuf::from("/tmp/from-root-path"))
        );
        assert_eq!(
            extract_workspace_root_from_json(&serde_json::json!({})),
            None
        );

        assert_eq!(
            xdg_dir_from(None, Some("/home/bob".into()), ".config"),
            Some(PathBuf::from("/home/bob/.config"))
        );
        assert_eq!(xdg_dir_from(None, None, ".cache"), None);
        assert_eq!(xdg_dir_from(None, Some("".into()), ".cache"), None);
    }

    #[test]
    fn zed_settings_non_object_shapes_and_directory_named_rstrans_json() {
        assert!(extract_zed_lsp_section(serde_json::json!({ "lsp": "bad" })).is_none());
        assert!(
            extract_zed_lsp_section(serde_json::json!({ "lsp": { "rstrans": 123 } })).is_none()
        );
        assert!(extract_zed_lsp_section(serde_json::json!("not an object")).is_none());

        // Deep merge works when global uses initialization_options and project uses settings.
        let dir = tempdir().expect("tempdir");
        let global_zed = dir.path().join("global.json");
        let project_zed = dir.path().join("project.json");
        let dir_named_file = dir.path().join("rstrans.json");
        fs::create_dir(&dir_named_file).expect("mkdir rstrans.json");
        fs::write(
            &global_zed,
            r#"{ "lsp": { "rstrans": { "initialization_options": { "hover": { "enabled": true } } } } }"#,
        )
        .expect("write global");
        fs::write(
            &project_zed,
            r#"{ "lsp": { "rstrans": { "settings": { "languages": { "target": "ko" } } } } }"#,
        )
        .expect("write project");

        // A directory at project_standalone is ignored (`is_file() == false`) and falls through.
        let (cfg, src) = load_config_from_paths(&ConfigPaths {
            project_standalone: Some(dir_named_file),
            project_zed_settings: Some(project_zed.clone()),
            global_zed_settings: Some(global_zed),
        })
        .expect("fall through directory standalone");
        assert_eq!(src, ConfigSource::ProjectZedSettingsFile(project_zed));
        assert!(cfg.hover.enabled);
        assert_eq!(cfg.languages.target, "ko");

        // Envelope unwrapping only triggers when `rstrans` is the sole key with object/null value.
        let multi_key = serde_json::json!({
            "rstrans": { "languages": { "target": "ja" } },
            "languages": { "target": "es" }
        });
        let (cfg_multi, src_multi) =
            resolve_for_lsp_update_with_paths(&ConfigPaths::default(), multi_key)
                .expect("multi-key payload");
        assert_eq!(src_multi, ConfigSource::LspPayload);
        assert_eq!(
            cfg_multi.languages.target, "es",
            "multi-key object must not unwrap inner rstrans key"
        );
    }

    #[test]
    fn fallback_cache_root_handles_empty_user_logname_and_unsafe_values() {
        let tmp = env::temp_dir();
        assert_eq!(
            fallback_cache_root_from(Some("dev_1"), Some("alice")),
            tmp.join("rstrans-dev_1"),
            "valid USER wins over LOGNAME"
        );
        assert_eq!(
            fallback_cache_root_from(Some(""), Some("alice")),
            tmp.join("rstrans-alice"),
            "empty USER must fall back to LOGNAME"
        );
        assert_eq!(
            fallback_cache_root_from(None, Some("bob-2")),
            tmp.join("rstrans-bob-2"),
            "missing USER must fall back to LOGNAME"
        );
        assert_eq!(
            fallback_cache_root_from(Some("../escape"), Some("alice")),
            tmp.join("rstrans-default"),
            "non-empty unsafe USER must fall back to default"
        );
        assert_eq!(
            fallback_cache_root_from(Some(""), Some("../bad")),
            tmp.join("rstrans-default"),
            "empty USER with unsafe LOGNAME must fall back to default"
        );
        assert_eq!(
            fallback_cache_root_from(None, None),
            tmp.join("rstrans-default"),
            "missing USER and LOGNAME must fall back to default"
        );
    }
}
