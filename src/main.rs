//! CLI entrypoint for `rstrans-lsp` (standalone LSP server, transparent stdio proxy, and utilities).

use std::ffi::OsString;

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "rstrans-lsp",
    version,
    about = "RsTrans LSP and transparent proxy for Zed on Linux"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Wrap a native stdio language server (e.g. rust-analyzer, clangd, gopls) to translate
    /// its hover documentation and diagnostics transparently.
    Proxy {
        /// Target language server executable and arguments (after `--`).
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        target: Vec<OsString>,
    },
    /// Remove the shared SQLite translation cache (`cache.sqlite3*`).
    ClearCache,
    /// Print the resolved SQLite cache database path.
    CachePath,
    /// Load and validate the active 4-tier configuration from the current directory.
    CheckConfig,
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}

fn main() -> Result<()> {
    init_logging();
    let cli = Cli::parse();

    match cli.command {
        None => rstrans_lsp::server::run_stdio(),
        Some(Command::Proxy { target }) => {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            rt.block_on(rstrans_lsp::proxy::run_proxy(target))
        }
        Some(Command::ClearCache) => {
            let db_path = rstrans_lsp::config::default_cache_db_path();
            let removed = rstrans_lsp::store::clear_disk_cache_files(&db_path)?;
            #[expect(clippy::print_stdout, reason = "CLI subcommand output")]
            {
                println!("Cleared {removed} cache file(s) at {}", db_path.display());
                println!("Restart language servers in Zed to flush in-memory LRU caches.");
            }
            Ok(())
        }
        Some(Command::CachePath) => {
            #[expect(clippy::print_stdout, reason = "CLI subcommand output")]
            {
                println!("{}", rstrans_lsp::config::default_cache_db_path().display());
            }
            Ok(())
        }
        Some(Command::CheckConfig) => {
            let (cfg, source) = rstrans_lsp::config::load_config()?;
            let validated = cfg.to_runtime_config()?;
            for provider in validated.providers.iter().filter(|p| p.enabled) {
                rstrans_engine::providers::build_provider(provider, &validated.network)
                    .map_err(|err| anyhow::anyhow!("invalid provider '{}': {err}", provider.id))?;
            }
            let enabled_providers: Vec<&str> = validated
                .providers
                .iter()
                .filter(|p| p.enabled)
                .map(|p| p.id.as_str())
                .collect();
            let provider_summary = if enabled_providers.is_empty() {
                "none (warning: no translation providers enabled)".to_owned()
            } else {
                enabled_providers.join(", ")
            };
            #[expect(clippy::print_stdout, reason = "CLI subcommand output")]
            {
                println!("Config source : {source:?}");
                println!("Providers     : {provider_summary}");
                println!(
                    "Languages     : {} -> {} (skip_if_target={})",
                    cfg.languages.source, cfg.languages.target, cfg.languages.skip_if_target_lang
                );
                println!(
                    "Hover         : enabled={} mode={:?}",
                    cfg.hover.enabled, cfg.hover.content_mode
                );
                println!(
                    "Browse        : mode={:?} max_line_width={} code_lens_position={:?} code_lens_layout={:?}",
                    cfg.browse.mode,
                    cfg.browse.max_line_width,
                    cfg.browse.code_lens_position,
                    cfg.browse.code_lens_layout
                );
                println!(
                    "Proxy         : hover={} diagnostics={} timeout_ms={} mode={:?}",
                    cfg.proxy.translate_hover,
                    cfg.proxy.translate_diagnostics,
                    cfg.proxy.hover_timeout_ms,
                    cfg.proxy.hover_content_mode
                );
                println!(
                    "Cache DB      : {}",
                    rstrans_lsp::config::default_cache_db_path().display()
                );
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standalone_mode_without_subcommand() {
        let cli = Cli::try_parse_from(["rstrans-lsp"]).expect("parse standalone");
        assert!(cli.command.is_none());
    }

    #[test]
    fn parses_proxy_mode_preserving_hyphenated_target_flags() {
        let cli = Cli::try_parse_from([
            "rstrans-lsp",
            "proxy",
            "--",
            "/usr/bin/clangd",
            "--background-index",
            "--clang-tidy",
        ])
        .expect("parse proxy");
        match cli.command {
            Some(Command::Proxy { target }) => {
                assert_eq!(
                    target,
                    vec![
                        OsString::from("/usr/bin/clangd"),
                        OsString::from("--background-index"),
                        OsString::from("--clang-tidy"),
                    ]
                );
            }
            other => panic!("expected proxy subcommand, got {other:?}"),
        }
    }

    #[test]
    fn rejects_proxy_subcommand_without_target() {
        assert!(Cli::try_parse_from(["rstrans-lsp", "proxy"]).is_err());
    }

    #[test]
    fn parses_utility_subcommands() {
        assert!(matches!(
            Cli::try_parse_from(["rstrans-lsp", "clear-cache"])
                .expect("clear-cache")
                .command,
            Some(Command::ClearCache)
        ));
        assert!(matches!(
            Cli::try_parse_from(["rstrans-lsp", "cache-path"])
                .expect("cache-path")
                .command,
            Some(Command::CachePath)
        ));
        assert!(matches!(
            Cli::try_parse_from(["rstrans-lsp", "check-config"])
                .expect("check-config")
                .command,
            Some(Command::CheckConfig)
        ));
    }
}
