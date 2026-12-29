//! End-to-end CLI tests for `rstrans-lsp` subcommands (`cache-path`, `clear-cache`, `check-config`).

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

fn run_cli(
    args: &[&str],
    workdir: &Path,
    cache_home: &Path,
    config_home: &Path,
) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_rstrans-lsp"))
        .args(args)
        .current_dir(workdir)
        .env("HOME", workdir)
        .env("XDG_CACHE_HOME", cache_home)
        .env("XDG_CONFIG_HOME", config_home)
        .output()
        .expect("spawn rstrans-lsp binary")
}

fn write_lsp_frame(writer: &mut impl Write, payload: &Value) {
    let body = serde_json::to_vec(payload).expect("serialize LSP payload");
    write!(writer, "Content-Length: {}\r\n\r\n", body.len()).expect("write LSP header");
    writer.write_all(&body).expect("write LSP body");
    writer.flush().expect("flush LSP frame");
}

fn read_lsp_frame(reader: &mut BufReader<impl Read>) -> Value {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read LSP header line");
        assert!(n > 0, "unexpected EOF while reading LSP headers");
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
            content_length = Some(rest.trim().parse::<usize>().expect("parse Content-Length"));
        }
    }
    let len = content_length.expect("Content-Length header must be present");
    let mut buf = vec![0_u8; len];
    reader.read_exact(&mut buf).expect("read LSP body bytes");
    serde_json::from_slice(&buf).expect("parse LSP JSON body")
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

#[test]
fn cli_clear_cache_when_empty_and_preserves_unrelated_siblings() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_home = dir.path().join("cache");
    let config_home = dir.path().join("config");
    fs::create_dir_all(&config_home).expect("mkdir config");

    // Empty / non-existent cache directory reports 0 files cleared.
    let empty_out = run_cli(&["clear-cache"], dir.path(), &cache_home, &config_home);
    assert!(empty_out.status.success(), "empty clear-cache failed");
    assert!(
        String::from_utf8_lossy(&empty_out.stdout).contains("Cleared 0 cache file(s)"),
        "expected 0 cleared: {}",
        String::from_utf8_lossy(&empty_out.stdout)
    );

    // Populated db + all 3 sidecars + unrelated siblings.
    let db_dir = cache_home.join("rstrans");
    fs::create_dir_all(&db_dir).expect("mkdir rstrans cache");
    let targets = [
        db_dir.join("cache.sqlite3"),
        db_dir.join("cache.sqlite3-wal"),
        db_dir.join("cache.sqlite3-shm"),
        db_dir.join("cache.sqlite3-journal"),
    ];
    for f in &targets {
        fs::write(f, b"cache-bytes").expect("write cache file");
    }
    let keep_bak = db_dir.join("cache.sqlite3.bak");
    let keep_txt = db_dir.join("readme.txt");
    fs::write(&keep_bak, b"keep-bak").expect("write bak");
    fs::write(&keep_txt, b"keep-txt").expect("write txt");

    let clear_out = run_cli(&["clear-cache"], dir.path(), &cache_home, &config_home);
    assert!(clear_out.status.success(), "clear-cache failed");
    assert!(
        String::from_utf8_lossy(&clear_out.stdout).contains("Cleared 4 cache file(s)"),
        "expected 4 cleared: {}",
        String::from_utf8_lossy(&clear_out.stdout)
    );
    for f in &targets {
        assert!(!f.exists(), "expected {} removed", f.display());
    }
    assert_eq!(fs::read(&keep_bak).expect("read bak"), b"keep-bak");
    assert_eq!(fs::read(&keep_txt).expect("read txt"), b"keep-txt");
}

#[test]
fn cli_check_config_discovers_three_tier_zed_and_standalone_precedence() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_home = dir.path().join("cache");
    let config_home = dir.path().join("config");
    let ws = dir.path().join("ws");
    fs::create_dir_all(config_home.join("zed")).expect("mkdir global zed");
    fs::create_dir_all(ws.join(".zed")).expect("mkdir project .zed");

    // Tier 3: global Zed settings.
    let global_file = config_home.join("zed").join("settings.json");
    fs::write(
        &global_file,
        r#"{
            "lsp": { "rstrans": { "settings": {
                "languages": { "target": "ja" },
                "hover": { "enabled": true },
                "proxy": { "hoverTimeoutMs": 1500 }
            } } }
        }"#,
    )
    .expect("write global zed");

    let out_global = run_cli(&["check-config"], &ws, &cache_home, &config_home);
    assert!(out_global.status.success(), "global check-config failed");
    let s_global = String::from_utf8_lossy(&out_global.stdout);
    assert!(s_global.contains(&global_file.display().to_string()));
    assert!(s_global.contains("auto -> ja"));
    assert!(s_global.contains("enabled=true"));
    assert!(s_global.contains("timeout_ms=1500"));

    // Tier 2: project .zed/settings.json deep-merges over global.
    let proj_zed = ws.join(".zed").join("settings.json");
    fs::write(
        &proj_zed,
        r#"{
            "lsp": { "rstrans": { "settings": {
                "languages": { "target": "de" },
                "browse": { "mode": "inlayHint" }
            } } }
        }"#,
    )
    .expect("write project zed");

    let out_proj = run_cli(&["check-config"], &ws, &cache_home, &config_home);
    assert!(out_proj.status.success(), "project check-config failed");
    let s_proj = String::from_utf8_lossy(&out_proj.stdout);
    assert!(s_proj.contains(&proj_zed.display().to_string()));
    assert!(s_proj.contains("auto -> de"));
    assert!(s_proj.contains("enabled=true"), "inherits global hover");
    assert!(s_proj.contains("timeout_ms=1500"), "inherits global proxy");
    assert!(s_proj.contains("mode=InlayHint"));

    // Tier 1: project .zed/rstrans.json overrides completely without inheriting lower tiers.
    let standalone = ws.join(".zed").join("rstrans.json");
    fs::write(&standalone, r#"{ "languages": { "target": "fr" } }"#).expect("write standalone");

    let out_t1 = run_cli(&["check-config"], &ws, &cache_home, &config_home);
    assert!(out_t1.status.success(), "standalone check-config failed");
    let s_t1 = String::from_utf8_lossy(&out_t1.stdout);
    assert!(s_t1.contains(&standalone.display().to_string()));
    assert!(s_t1.contains("auto -> fr"));
    assert!(
        s_t1.contains("enabled=false"),
        "tier 1 must not merge tier 3"
    );
    assert!(
        s_t1.contains("timeout_ms=500"),
        "tier 1 uses default timeout"
    );
}

#[test]
fn cli_check_config_enforces_extract_ttl_language_and_duplicate_provider_bounds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_home = dir.path().join("cache");
    let config_home = dir.path().join("config");
    let ws = dir.path().join("ws");
    fs::create_dir_all(&config_home).expect("mkdir config");
    fs::create_dir_all(ws.join(".zed")).expect("mkdir .zed");
    let cfg_path = ws.join(".zed").join("rstrans.json");

    for (label, body, expected_err) in [
        (
            "maxFileSizeBytes=100",
            r#"{ "extract": { "maxFileSizeBytes": 100 } }"#,
            "maxFileSizeBytes",
        ),
        (
            "maxFileSizeBytes=1023",
            r#"{ "extract": { "maxFileSizeBytes": 1023 } }"#,
            "maxFileSizeBytes",
        ),
        ("ttlDays=0", r#"{ "cache": { "ttlDays": 0 } }"#, "ttlDays"),
        (
            "target=auto",
            r#"{ "languages": { "target": "auto" } }"#,
            "languages.target",
        ),
        (
            "duplicate provider id",
            r#"{ "providers": [{ "id": "dup", "type": "google" }, { "id": "dup", "type": "bing" }] }"#,
            "duplicate provider id",
        ),
    ] {
        fs::write(&cfg_path, body).expect("write invalid cfg");
        let out = run_cli(&["check-config"], &ws, &cache_home, &config_home);
        assert!(!out.status.success(), "{label} must exit non-zero");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected_err),
            "{label} stderr should mention {expected_err}, got: {stderr}"
        );
    }

    // Boundary maxFileSizeBytes=1024 and ttlDays=1 must succeed.
    fs::write(
        &cfg_path,
        r#"{ "extract": { "maxFileSizeBytes": 1024 }, "cache": { "ttlDays": 1 } }"#,
    )
    .expect("write valid boundary cfg");
    let ok = run_cli(&["check-config"], &ws, &cache_home, &config_home);
    assert!(ok.status.success(), "valid boundary config must succeed");
}

#[test]
fn cli_check_config_supports_jsonc_bom_and_multiple_providers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_home = dir.path().join("cache");
    let config_home = dir.path().join("config");
    let ws = dir.path().join("ws");
    fs::create_dir_all(&config_home).expect("mkdir config");
    fs::create_dir_all(ws.join(".zed")).expect("mkdir .zed");
    fs::write(
        ws.join(".zed").join("rstrans.json"),
        "\u{FEFF}{\n// line comment\n/* block comment */\n\"providers\": [\n  { \"id\": \"primary-g\", \"type\": \"google\" },\n  { \"id\": \"fallback-b\", \"type\": \"bing\" },\n],\n}",
    )
    .expect("write jsonc");

    let out = run_cli(&["check-config"], &ws, &cache_home, &config_home);
    assert!(out.status.success(), "jsonc with BOM must succeed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Providers     : primary-g, fallback-b"),
        "expected both providers in order: {stdout}"
    );
}

#[test]
fn cli_help_version_invalid_subcommand_and_proxy_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_home = dir.path().join("cache");
    let config_home = dir.path().join("config");
    fs::create_dir_all(&config_home).expect("mkdir config");

    let help = run_cli(&["--help"], dir.path(), &cache_home, &config_home);
    assert!(help.status.success(), "--help must succeed");
    let help_out = String::from_utf8_lossy(&help.stdout);
    for sub in ["proxy", "clear-cache", "cache-path", "check-config"] {
        assert!(help_out.contains(sub), "--help missing {sub}: {help_out}");
    }

    let version = run_cli(&["--version"], dir.path(), &cache_home, &config_home);
    assert!(version.status.success(), "--version must succeed");
    assert!(
        String::from_utf8_lossy(&version.stdout).contains("rstrans-lsp"),
        "--version should include binary name"
    );

    let bad_sub = run_cli(&["does-not-exist"], dir.path(), &cache_home, &config_home);
    assert!(!bad_sub.status.success(), "unknown subcommand must fail");

    let proxy_no_cmd = run_cli(&["proxy"], dir.path(), &cache_home, &config_home);
    assert!(
        !proxy_no_cmd.status.success(),
        "proxy without backend command must fail"
    );

    let proxy_empty_sep = run_cli(&["proxy", "--"], dir.path(), &cache_home, &config_home);
    assert!(
        !proxy_empty_sep.status.success(),
        "proxy -- without backend command must fail"
    );

    let proxy_missing_bin = run_cli(
        &["proxy", "--", "/nonexistent-rstrans-backend-999999"],
        dir.path(),
        &cache_home,
        &config_home,
    );
    assert!(
        !proxy_missing_bin.status.success(),
        "proxy targeting nonexistent executable must fail cleanly"
    );
}

#[test]
fn cli_cache_path_falls_back_to_home_when_xdg_cache_home_unset() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("fake-home");
    let config_home = dir.path().join("config");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&config_home).expect("mkdir config");

    let out = Command::new(env!("CARGO_BIN_EXE_rstrans-lsp"))
        .arg("cache-path")
        .current_dir(dir.path())
        .env("HOME", &home)
        .env_remove("XDG_CACHE_HOME")
        .env("XDG_CONFIG_HOME", &config_home)
        .output()
        .expect("spawn cache-path");
    assert!(out.status.success(), "cache-path without XDG failed");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        home.join(".cache")
            .join("rstrans")
            .join("cache.sqlite3")
            .to_string_lossy()
    );
}

#[test]
fn cli_standalone_stdio_binary_handles_shutdown_and_direct_exit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_home = dir.path().join("cache");
    let config_home = dir.path().join("config");
    fs::create_dir_all(&config_home).expect("mkdir config");

    // 1. Standard initialize -> shutdown -> exit lifecycle over real stdio pipes.
    let mut child = Command::new(env!("CARGO_BIN_EXE_rstrans-lsp"))
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("XDG_CACHE_HOME", &cache_home)
        .env("XDG_CONFIG_HOME", &config_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn standalone rstrans-lsp");

    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
    write_lsp_frame(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "capabilities": {} } }),
    );
    let init_resp = read_lsp_frame(&mut stdout);
    assert_eq!(init_resp["id"], 1);
    assert!(init_resp["result"]["capabilities"]["hoverProvider"].is_boolean());
    write_lsp_frame(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    );
    write_lsp_frame(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": null }),
    );
    let shut_resp = read_lsp_frame(&mut stdout);
    assert_eq!(shut_resp["id"], 2);
    write_lsp_frame(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "exit", "params": null }),
    );
    drop(stdin);
    assert!(
        child.wait().expect("wait child").success(),
        "standard stdio shutdown must exit 0"
    );

    // 2. Direct exit without prior shutdown also terminates cleanly.
    let mut child2 = Command::new(env!("CARGO_BIN_EXE_rstrans-lsp"))
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("XDG_CACHE_HOME", &cache_home)
        .env("XDG_CONFIG_HOME", &config_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn standalone rstrans-lsp direct exit");
    let mut stdin2 = child2.stdin.take().expect("stdin2");
    let mut stdout2 = BufReader::new(child2.stdout.take().expect("stdout2"));
    write_lsp_frame(
        &mut stdin2,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "capabilities": {} } }),
    );
    let _ = read_lsp_frame(&mut stdout2);
    write_lsp_frame(
        &mut stdin2,
        &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    );
    write_lsp_frame(
        &mut stdin2,
        &json!({ "jsonrpc": "2.0", "method": "exit", "params": null }),
    );
    drop(stdin2);
    assert!(
        child2.wait().expect("wait child2").success(),
        "direct exit without shutdown must exit 0"
    );
}

#[test]
fn cli_cache_path_fallback_sanitizes_user_and_check_config_rejects_bad_header_key() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_home = dir.path().join("cache");
    let config_home = dir.path().join("config");
    let ws = dir.path().join("ws");
    fs::create_dir_all(&config_home).expect("mkdir config");
    fs::create_dir_all(ws.join(".zed")).expect("mkdir .zed");

    // Fallback cache root with valid USER when XDG_CACHE_HOME and HOME are unset.
    let valid_user = Command::new(env!("CARGO_BIN_EXE_rstrans-lsp"))
        .arg("cache-path")
        .current_dir(&ws)
        .env_remove("XDG_CACHE_HOME")
        .env("XDG_CONFIG_HOME", &config_home)
        .env_remove("HOME")
        .env("USER", "dev_user-1")
        .env_remove("LOGNAME")
        .output()
        .expect("spawn cache-path valid USER");
    assert!(valid_user.status.success());
    let valid_path = String::from_utf8_lossy(&valid_user.stdout);
    assert!(
        valid_path
            .trim()
            .ends_with("rstrans-dev_user-1/cache.sqlite3"),
        "expected sanitized user fallback path, got: {valid_path}"
    );

    // Unsafe USER containing path traversal characters must fall back to `rstrans-default`.
    let unsafe_user = Command::new(env!("CARGO_BIN_EXE_rstrans-lsp"))
        .arg("cache-path")
        .current_dir(&ws)
        .env_remove("XDG_CACHE_HOME")
        .env("XDG_CONFIG_HOME", &config_home)
        .env_remove("HOME")
        .env("USER", "../escape")
        .env_remove("LOGNAME")
        .output()
        .expect("spawn cache-path unsafe USER");
    assert!(unsafe_user.status.success());
    let unsafe_path = String::from_utf8_lossy(&unsafe_user.stdout);
    assert!(
        unsafe_path
            .trim()
            .ends_with("rstrans-default/cache.sqlite3"),
        "unsafe USER must fall back to rstrans-default, got: {unsafe_path}"
    );

    // Provider API key with newline must be rejected during check-config provider construction.
    fs::write(
        ws.join(".zed").join("rstrans.json"),
        r#"{ "providers": [{ "id": "bad-hdr", "type": "openaiCompatible", "baseUrl": "https://api.example.com/v1", "model": "m", "apiKey": "line1\nline2" }] }"#,
    )
    .expect("write bad header key config");
    let bad_hdr = run_cli(&["check-config"], &ws, &cache_home, &config_home);
    assert!(
        !bad_hdr.status.success(),
        "newline in API key must fail check-config"
    );
    assert!(
        String::from_utf8_lossy(&bad_hdr.stderr).contains("invalid provider 'bad-hdr'"),
        "expected provider error in stderr: {}",
        String::from_utf8_lossy(&bad_hdr.stderr)
    );
}
