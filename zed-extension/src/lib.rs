use std::collections::BTreeMap;

use zed_extension_api::{self as zed, settings::LspSettings};

const SERVER_ID: &str = "rstrans";
const BINARY_NAME: &str = "rstrans-lsp";

struct RsTransExtension;

fn select_lsp_settings_value(
    settings: Option<zed::serde_json::Value>,
    initialization_options: Option<zed::serde_json::Value>,
) -> Option<zed::serde_json::Value> {
    settings.or(initialization_options)
}

fn resolve_lsp_settings(
    language_server_id: &zed::LanguageServerId,
    worktree: &zed::Worktree,
) -> Option<zed::serde_json::Value> {
    if language_server_id.as_ref() != SERVER_ID {
        return None;
    }
    LspSettings::for_worktree(SERVER_ID, worktree)
        .ok()
        .and_then(|s| select_lsp_settings_value(s.settings, s.initialization_options))
}

fn resolve_binary_command<F>(
    configured_path: Option<String>,
    lookup_in_path: F,
) -> zed::Result<String>
where
    F: FnOnce(&str) -> Option<String>,
{
    configured_path
        .and_then(|p| {
            let trimmed = p.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.len() == p.len() {
                Some(p)
            } else {
                Some(trimmed.to_owned())
            }
        })
        .or_else(|| lookup_in_path(BINARY_NAME))
        .ok_or_else(|| {
            format!(
                "`{BINARY_NAME}` not found in PATH. Install it with `cargo install --path .` or set `lsp.rstrans.binary.path` in Zed settings.json."
            )
        })
}

fn merge_command_env<I>(
    shell_env: Vec<(String, String)>,
    overrides: Option<I>,
) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut env_map: BTreeMap<String, String> = shell_env.into_iter().collect();
    if let Some(overrides) = overrides {
        env_map.extend(overrides);
    }
    env_map.into_iter().collect()
}

impl zed::Extension for RsTransExtension {
    fn new() -> Self {
        Self
    }

    fn language_server_command(
        &mut self,
        language_server_id: &zed::LanguageServerId,
        worktree: &zed::Worktree,
    ) -> zed::Result<zed::Command> {
        if language_server_id.as_ref() != SERVER_ID {
            return Err(format!("unknown language server: {language_server_id}"));
        }

        let (path, args, env) = LspSettings::for_worktree(SERVER_ID, worktree)
            .ok()
            .and_then(|settings| settings.binary)
            .map_or((None, None, None), |b| (b.path, b.arguments, b.env));

        let command = resolve_binary_command(path, |bin| worktree.which(bin))?;
        let merged_env = merge_command_env(worktree.shell_env(), env);

        Ok(zed::Command {
            command,
            args: args.unwrap_or_default(),
            env: merged_env,
        })
    }

    fn language_server_initialization_options(
        &mut self,
        language_server_id: &zed::LanguageServerId,
        worktree: &zed::Worktree,
    ) -> zed::Result<Option<zed::serde_json::Value>> {
        Ok(resolve_lsp_settings(language_server_id, worktree))
    }

    fn language_server_workspace_configuration(
        &mut self,
        language_server_id: &zed::LanguageServerId,
        worktree: &zed::Worktree,
    ) -> zed::Result<Option<zed::serde_json::Value>> {
        Ok(resolve_lsp_settings(language_server_id, worktree))
    }
}

zed::register_extension!(RsTransExtension);

#[cfg(test)]
mod tests {
    use super::*;
    use zed::Extension as _;

    #[test]
    fn extension_constructor_and_identifiers_are_consistent() {
        let _ext = RsTransExtension::new();
        assert_eq!(SERVER_ID, "rstrans");
        assert_eq!(BINARY_NAME, "rstrans-lsp");
    }

    #[test]
    fn select_lsp_settings_prefers_settings_over_initialization_options() {
        let s = zed::serde_json::json!({ "languages": { "target": "ja" } });
        let init = zed::serde_json::json!({ "languages": { "target": "fr" } });
        assert_eq!(
            select_lsp_settings_value(Some(s.clone()), Some(init.clone())),
            Some(s),
            "settings must win over initialization_options"
        );
        assert_eq!(
            select_lsp_settings_value(None, Some(init.clone())),
            Some(init),
            "must fall back to initialization_options when settings is None"
        );
        assert_eq!(
            select_lsp_settings_value(None, None),
            None,
            "must return None when both are absent"
        );
    }

    #[test]
    fn resolve_binary_command_trims_path_and_falls_back_to_which() {
        let explicit = resolve_binary_command(Some("  /opt/bin/rstrans-lsp  ".to_owned()), |_| {
            Some("/usr/bin/rstrans-lsp".to_owned())
        })
        .expect("explicit trimmed path");
        assert_eq!(explicit, "/opt/bin/rstrans-lsp");

        let exact = resolve_binary_command(Some("/opt/bin/rstrans-lsp".to_owned()), |_| {
            Some("/usr/bin/rstrans-lsp".to_owned())
        })
        .expect("already-trimmed path");
        assert_eq!(exact, "/opt/bin/rstrans-lsp");

        let whitespace_fallback = resolve_binary_command(Some("   \t  ".to_owned()), |bin| {
            assert_eq!(bin, BINARY_NAME, "fallback lookup must request rstrans-lsp");
            Some("/usr/local/bin/rstrans-lsp".to_owned())
        })
        .expect("whitespace path must fall back to which");
        assert_eq!(whitespace_fallback, "/usr/local/bin/rstrans-lsp");

        let none_fallback = resolve_binary_command(None, |_| Some("/bin/rstrans-lsp".to_owned()))
            .expect("none path falls back to which");
        assert_eq!(none_fallback, "/bin/rstrans-lsp");

        let missing = resolve_binary_command(None, |_| None).expect_err("missing binary must fail");
        assert!(missing.contains(BINARY_NAME));
        assert!(missing.contains("lsp.rstrans.binary.path"));
    }

    #[test]
    fn merge_command_env_seeds_shell_env_and_overlays_binary_overrides() {
        let shell_env = vec![
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            (
                "HTTPS_PROXY".to_owned(),
                "http://shell-proxy:8080".to_owned(),
            ),
        ];
        let overrides = vec![
            (
                "HTTPS_PROXY".to_owned(),
                "http://override-proxy:9090".to_owned(),
            ),
            ("RUST_LOG".to_owned(), "debug".to_owned()),
        ];

        let merged = merge_command_env(shell_env.clone(), Some(overrides));
        assert_eq!(
            merged,
            vec![
                (
                    "HTTPS_PROXY".to_owned(),
                    "http://override-proxy:9090".to_owned()
                ),
                ("PATH".to_owned(), "/usr/bin".to_owned()),
                ("RUST_LOG".to_owned(), "debug".to_owned()),
            ],
            "binary.env must override colliding shell_env keys while preserving others"
        );

        let no_overrides = merge_command_env::<Vec<(String, String)>>(shell_env, None);
        assert_eq!(
            no_overrides,
            vec![
                (
                    "HTTPS_PROXY".to_owned(),
                    "http://shell-proxy:8080".to_owned()
                ),
                ("PATH".to_owned(), "/usr/bin".to_owned()),
            ]
        );
    }
}
