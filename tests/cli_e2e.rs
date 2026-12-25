//! End-to-end CLI tests for `rstrans-lsp` subcommands (`cache-path`, `clear-cache`, `check-config`).

use std::fs;
use std::path::Path;
use std::process::Command;

fn run_cli(
    args: &[&str],
    workdir: &Path,
    cache_home: &Path,
    config_home: &Path,
) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_rstrans-lsp"))
        .args(args)
        .current_dir(workdir)
        .env("XDG_CACHE_HOME", cache_home)
        .env("XDG_CONFIG_HOME", config_home)
        .output()
        .expect("spawn rstrans-lsp binary")
}

#[test]
fn cli_cache_path_and_clear_cache_manage_sqlite_and_sidecars() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_home = dir.path().join("cache");
    let config_home = dir.path().join("config");
    fs::create_dir_all(&config_home).expect("mkdir config");

    let path_out = run_cli(&["cache-path"], dir.path(), &cache_home, &config_home);
    assert!(path_out.status.success(), "cache-path failed: {path_out:?}");
    let expected_db = cache_home.join("rstrans").join("cache.sqlite3");
    assert_eq!(
        String::from_utf8_lossy(&path_out.stdout).trim(),
        expected_db.to_string_lossy()
    );

    let db_dir = expected_db.parent().expect("db parent");
    fs::create_dir_all(db_dir).expect("mkdir db_dir");
    let sidecars = [
        expected_db.clone(),
        db_dir.join("cache.sqlite3-wal"),
        db_dir.join("cache.sqlite3-shm"),
    ];
    for file in &sidecars {
        fs::write(file, b"stub").expect("write sidecar");
    }

    let clear_out = run_cli(&["clear-cache"], dir.path(), &cache_home, &config_home);
    assert!(
        clear_out.status.success(),
        "clear-cache failed: {clear_out:?}"
    );
    let stdout = String::from_utf8_lossy(&clear_out.stdout);
    assert!(
        stdout.contains("Cleared 3 cache file(s)"),
        "unexpected clear-cache stdout: {stdout}"
    );
    for file in &sidecars {
        assert!(!file.exists(), "expected {} to be removed", file.display());
    }
}

#[test]
fn cli_check_config_valid_default_and_project_standalone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_home = dir.path().join("cache");
    let config_home = dir.path().join("config");
    let ws = dir.path().join("ws");
    fs::create_dir_all(&config_home).expect("mkdir config");
    fs::create_dir_all(&ws).expect("mkdir ws");

    let default_out = run_cli(&["check-config"], &ws, &cache_home, &config_home);
    assert!(
        default_out.status.success(),
        "default check-config failed: {default_out:?}"
    );
    let default_stdout = String::from_utf8_lossy(&default_out.stdout);
    assert!(
        default_stdout.contains("Config source : built-in defaults"),
        "expected default source: {default_stdout}"
    );
    assert!(
        default_stdout.contains("Providers     : google-free"),
        "expected default google-free provider: {default_stdout}"
    );

    let zed_dir = ws.join(".zed");
    fs::create_dir_all(&zed_dir).expect("mkdir .zed");
    let cfg_path = zed_dir.join("rstrans.json");
    fs::write(
        &cfg_path,
        r#"{ "providers": [{ "id": "off", "type": "google", "enabled": false }] }"#,
    )
    .expect("write standalone config");

    let custom_out = run_cli(&["check-config"], &ws, &cache_home, &config_home);
    assert!(
        custom_out.status.success(),
        "disabled-provider check-config should succeed: {custom_out:?}"
    );
    let custom_stdout = String::from_utf8_lossy(&custom_out.stdout);
    assert!(
        custom_stdout.contains(&cfg_path.display().to_string()),
        "expected standalone config path in stdout: {custom_stdout}"
    );
    assert!(
        custom_stdout.contains("none (warning: no translation providers enabled)"),
        "expected disabled-provider warning: {custom_stdout}"
    );
}

#[test]
fn cli_check_config_rejects_syntax_semantic_and_provider_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_home = dir.path().join("cache");
    let config_home = dir.path().join("config");
    let ws = dir.path().join("ws");
    let zed_dir = ws.join(".zed");
    fs::create_dir_all(&config_home).expect("mkdir config");
    fs::create_dir_all(&zed_dir).expect("mkdir .zed");
    let cfg_path = zed_dir.join("rstrans.json");

    fs::write(&cfg_path, "{ invalid json").expect("write syntax error");
    let syntax_out = run_cli(&["check-config"], &ws, &cache_home, &config_home);
    assert!(
        !syntax_out.status.success(),
        "syntax error must exit non-zero"
    );

    fs::write(&cfg_path, r#"{ "network": { "timeoutMs": 0 } }"#).expect("write semantic error");
    let semantic_out = run_cli(&["check-config"], &ws, &cache_home, &config_home);
    assert!(
        !semantic_out.status.success(),
        "semantic validation error must exit non-zero"
    );

    fs::write(
        &cfg_path,
        r#"{ "providers": [{ "id": "g2", "type": "google2", "enabled": true }] }"#,
    )
    .expect("write provider error");
    let provider_out = run_cli(&["check-config"], &ws, &cache_home, &config_home);
    assert!(
        !provider_out.status.success(),
        "invalid google2 provider must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&provider_out.stderr);
    assert!(
        stderr.contains("invalid provider 'g2'"),
        "expected provider error in stderr: {stderr}"
    );
}
