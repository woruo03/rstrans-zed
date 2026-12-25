use std::collections::BTreeMap;

use zed_extension_api::{self as zed, settings::LspSettings};

const SERVER_ID: &str = "rstrans";
const BINARY_NAME: &str = "rstrans-lsp";

struct RsTransExtension;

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

        let command = path
            .and_then(|p| {
                let trimmed = p.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            })
            .or_else(|| worktree.which(BINARY_NAME))
            .ok_or_else(|| {
                format!(
                    "`{BINARY_NAME}` not found in PATH. Install it with `cargo install --path .` or set `lsp.rstrans.binary.path` in Zed settings.json."
                )
            })?;

        let mut env_map: BTreeMap<String, String> = worktree.shell_env().into_iter().collect();
        if let Some(overrides) = env {
            env_map.extend(overrides);
        }

        Ok(zed::Command {
            command,
            args: args.unwrap_or_default(),
            env: env_map.into_iter().collect(),
        })
    }

    fn language_server_initialization_options(
        &mut self,
        language_server_id: &zed::LanguageServerId,
        worktree: &zed::Worktree,
    ) -> zed::Result<Option<zed::serde_json::Value>> {
        if language_server_id.as_ref() != SERVER_ID {
            return Ok(None);
        }
        let settings = LspSettings::for_worktree(SERVER_ID, worktree)
            .ok()
            .and_then(|s| s.settings.or(s.initialization_options));
        Ok(settings)
    }

    fn language_server_workspace_configuration(
        &mut self,
        language_server_id: &zed::LanguageServerId,
        worktree: &zed::Worktree,
    ) -> zed::Result<Option<zed::serde_json::Value>> {
        if language_server_id.as_ref() != SERVER_ID {
            return Ok(None);
        }
        let settings = LspSettings::for_worktree(SERVER_ID, worktree)
            .ok()
            .and_then(|s| s.settings);
        Ok(settings)
    }
}

zed::register_extension!(RsTransExtension);
