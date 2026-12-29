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
            let res = rt.block_on(rstrans_lsp::proxy::run_proxy(target));
            rt.shutdown_timeout(std::time::Duration::from_millis(200));
            res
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
            let mut enabled_providers = Vec::new();
            for provider in validated.providers.iter().filter(|p| p.enabled) {
                rstrans_engine::providers::build_provider(provider, &validated.network)
                    .map_err(|err| anyhow::anyhow!("invalid provider '{}': {err}", provider.id))?;
                enabled_providers.push(provider.id.as_str());
            }
            let provider_summary = if enabled_providers.is_empty() {
                "none (warning: no translation providers enabled)".to_owned()
            } else {
                enabled_providers.join(", ")
            };
            #[expect(clippy::print_stdout, reason = "CLI subcommand output")]
            {
                println!("Config source : {source}");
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

    #[test]
    fn parses_proxy_mode_without_double_dash_and_single_binary() {
        let single =
            Cli::try_parse_from(["rstrans-lsp", "proxy", "rust-analyzer"]).expect("single binary");
        match single.command {
            Some(Command::Proxy { target }) => {
                assert_eq!(target, vec![OsString::from("rust-analyzer")]);
            }
            other => panic!("expected proxy subcommand, got {other:?}"),
        }

        let no_sep = Cli::try_parse_from([
            "rstrans-lsp",
            "proxy",
            "clangd",
            "-j=4",
            "--log=verbose",
            "extra",
        ])
        .expect("proxy without --");
        match no_sep.command {
            Some(Command::Proxy { target }) => {
                assert_eq!(
                    target,
                    vec![
                        OsString::from("clangd"),
                        OsString::from("-j=4"),
                        OsString::from("--log=verbose"),
                        OsString::from("extra"),
                    ]
                );
            }
            other => panic!("expected proxy subcommand, got {other:?}"),
        }
    }

    #[test]
    fn rejects_proxy_with_empty_double_dash_target() {
        let err = Cli::try_parse_from(["rstrans-lsp", "proxy", "--"])
            .expect_err("proxy -- without backend must fail");
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn rejects_unknown_subcommands_and_unexpected_flags() {
        assert_eq!(
            Cli::try_parse_from(["rstrans-lsp", "unknown-cmd"])
                .expect_err("unknown subcommand")
                .kind(),
            clap::error::ErrorKind::InvalidSubcommand
        );
        assert_eq!(
            Cli::try_parse_from(["rstrans-lsp", "--unknown-flag"])
                .expect_err("unknown top-level flag")
                .kind(),
            clap::error::ErrorKind::UnknownArgument
        );
        assert_eq!(
            Cli::try_parse_from(["rstrans-lsp", "check-config", "--config", "a.json"])
                .expect_err("unexpected flag on check-config")
                .kind(),
            clap::error::ErrorKind::UnknownArgument
        );
        assert!(Cli::try_parse_from(["rstrans-lsp", "clear-cache", "extra"]).is_err());
        assert!(Cli::try_parse_from(["rstrans-lsp", "cache-path", "--extra"]).is_err());
    }

    #[test]
    fn help_and_version_flags_report_expected_clap_error_kinds() {
        let help = Cli::try_parse_from(["rstrans-lsp", "--help"]).expect_err("help exits");
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
        let help_text = help.to_string();
        for sub in ["proxy", "clear-cache", "cache-path", "check-config"] {
            assert!(
                help_text.contains(sub),
                "top-level --help should mention {sub}: {help_text}"
            );
        }

        let ver = Cli::try_parse_from(["rstrans-lsp", "--version"]).expect_err("version exits");
        assert_eq!(ver.kind(), clap::error::ErrorKind::DisplayVersion);
        assert!(ver.to_string().contains("rstrans-lsp"));

        let proxy_help =
            Cli::try_parse_from(["rstrans-lsp", "proxy", "--help"]).expect_err("proxy help");
        assert_eq!(proxy_help.kind(), clap::error::ErrorKind::DisplayHelp);

        let check_help = Cli::try_parse_from(["rstrans-lsp", "check-config", "--help"])
            .expect_err("check-config help");
        assert_eq!(check_help.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    #[test]
    fn clap_command_definition_passes_debug_assert() {
        <Cli as clap::CommandFactory>::command().debug_assert();
    }
}
