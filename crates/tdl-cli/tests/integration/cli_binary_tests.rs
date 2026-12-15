use clap::{CommandFactory, Parser};

use tdl_cli::cli::Cli;

use crate::common::tdln_cmd;

#[test]
fn binary_honors_boolish_envs_jsonl_single_line_and_api_id_validation() {
    let tmp = tempfile::tempdir().expect("tempdir");

    for (key, val) in [
        ("TDLN_DEBUG", "1"),
        ("TDLN_DEBUG", "0"),
        ("TDLN_DISABLE_PROGRESS_PS", "1"),
        ("TDLN_DISABLE_PROGRESS_PS", "0"),
    ] {
        let out = tdln_cmd()
            .arg("version")
            .env("HOME", tmp.path())
            .env(key, val)
            .output()
            .expect("run tdl version with boolish env");
        assert!(
            out.status.success(),
            "{key}={val} failed: status={} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    for key in ["TDLN_DEBUG", "TDLN_DISABLE_PROGRESS_PS"] {
        let bad = tdln_cmd()
            .arg("version")
            .env("HOME", tmp.path())
            .env(key, "not_a_bool")
            .output()
            .expect("run tdl version with invalid boolish env");
        assert_eq!(bad.status.code(), Some(2), "invalid {key} should exit 2");
    }

    // doctor --jsonl, version --jsonl, and ext ls --jsonl must emit single-line JSONL
    for args in [
        vec!["doctor", "--jsonl"],
        vec!["version", "--jsonl"],
        vec!["ext", "ls", "--jsonl"],
    ] {
        let out = tdln_cmd()
            .args(&args)
            .env("HOME", tmp.path())
            .env("TDLN_DATA_DIR", tmp.path())
            // Keep doctor's DC probe on a closed local port instead of a real DC.
            .env("TDLN_MTPROTO_ENDPOINT", "127.0.0.1:9")
            .output()
            .expect("run jsonl command");
        assert!(
            out.status.success(),
            "args={args:?} failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout_str = String::from_utf8(out.stdout).expect("utf8 stdout");
        let lines: Vec<&str> = stdout_str.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "expected single-line JSONL for {args:?}, got {} lines: {stdout_str:?}",
            lines.len()
        );
        let parsed: serde_json::Value =
            serde_json::from_str(lines[0]).expect("valid JSON on JSONL line");
        assert!(parsed.is_object(), "expected JSON object in {parsed}");
    }

    // Partial / malformed TDLN_API_ID / TDLN_API_HASH must exit 2
    for envs in [
        vec![("TDLN_API_ID", "not_an_int")],
        vec![("TDLN_API_ID", "12345")],
        vec![("TDLN_API_HASH", "custom_hash_only")],
    ] {
        let mut cmd = tdln_cmd();
        cmd.args(["doctor", "--json"])
            .env("HOME", tmp.path())
            .env("TDLN_DATA_DIR", tmp.path());
        for (k, v) in &envs {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("run doctor with invalid API env");
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {envs:?}, got {:?}",
            out.status.code()
        );
        assert!(out.stdout.is_empty(), "expected empty stdout on exit 2");
        assert!(!out.stderr.is_empty(), "expected diagnostic on stderr");
    }
}

#[test]
fn negative_topic_and_reply_flags_fail_with_usage_exit_code_2() {
    let bad_cases: [&[&str]; 6] = [
        &["tdln", "up", "-p", "a.txt", "-c", "testchat", "--topic=-1"],
        &[
            "tdln", "up", "-p", "a.txt", "-c", "testchat", "--topic", "-1",
        ],
        &[
            "tdln",
            "forward",
            "--from",
            "https://t.me/testchat/1",
            "--to",
            "testchat",
            "--topic=-1",
        ],
        &[
            "tdln",
            "forward",
            "--from",
            "https://t.me/testchat/1",
            "--to",
            "testchat",
            "--topic",
            "-1",
        ],
        &[
            "tdln",
            "chat",
            "export",
            "-c",
            "testchat",
            "--topic=-1",
            "-o",
            "out.json",
        ],
        &[
            "tdln",
            "chat",
            "export",
            "-c",
            "testchat",
            "--reply=-1",
            "-o",
            "out.json",
        ],
    ];
    for args in bad_cases {
        assert!(
            Cli::try_parse_from(args.iter().copied()).is_err(),
            "expected parse error for {args:?}"
        );
    }

    // Binary invocation must exit with code 2 (Usage), never proceed to auth/engine (code 3).
    let tmp = tempfile::tempdir().expect("tempdir");
    for cli_args in [
        vec!["up", "-p", "a.txt", "-c", "testchat", "--topic=-1"],
        vec![
            "forward",
            "--from",
            "https://t.me/testchat/1",
            "--to",
            "testchat",
            "--topic=-1",
        ],
        vec![
            "chat",
            "export",
            "-c",
            "testchat",
            "--topic=-1",
            "-o",
            "out.json",
        ],
        vec![
            "chat",
            "export",
            "-c",
            "testchat",
            "--reply=-1",
            "-o",
            "out.json",
        ],
    ] {
        let out = tdln_cmd()
            .args(&cli_args)
            .env("HOME", tmp.path())
            .env("TDLN_DATA_DIR", tmp.path())
            .output()
            .expect("run tdl with negative topic");
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit code 2 for {cli_args:?}, got {:?} (stderr={})",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // --topic=0 remains accepted on CLI for Go-compat omission (still requires --chat on `up`).
    assert!(
        Cli::try_parse_from(["tdln", "up", "-p", "a.txt", "-c", "testchat", "--topic=0"]).is_ok()
    );
    assert!(
        Cli::try_parse_from([
            "tdln",
            "forward",
            "--from",
            "https://t.me/testchat/1",
            "--to",
            "testchat",
            "--topic=0",
        ])
        .is_ok()
    );
    assert!(Cli::try_parse_from(["tdln", "chat", "export", "-c", "testchat", "--topic=0"]).is_ok());
}

#[test]
fn extension_subcommands_honor_json_and_jsonl_output_contracts() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("extensions/tdl-foo"))
        .expect("create legacy extension");

    for (args, expected_code, expected_action) in [
        (
            vec!["ext", "install", "--dry-run", "owner/repo", "--json"],
            0,
            "install",
        ),
        (vec!["ext", "install", "owner/repo", "--json"], 1, "install"),
        (vec!["ext", "upgrade", "--dry-run", "--jsonl"], 0, "upgrade"),
        (
            vec!["ext", "remove", "--dry-run", "foo", "--jsonl"],
            0,
            "remove",
        ),
    ] {
        let out = tdln_cmd()
            .args(&args)
            .env("HOME", tmp.path())
            .env("TDLN_DATA_DIR", tmp.path())
            .output()
            .expect("run ext json");
        assert_eq!(
            out.status.code(),
            Some(expected_code),
            "unexpected exit for {args:?}: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("valid JSON stdout for ext command");
        assert_eq!(parsed["action"], expected_action);
        assert_eq!(parsed["deprecated"], true);
    }
}

#[test]
fn pool_help_and_update_skip_user_data_dir_sqlite_init() {
    let mut cmd = Cli::command();
    let mut help_buf = Vec::new();
    cmd.write_long_help(&mut help_buf).expect("render help");
    let help_str = String::from_utf8(help_buf).expect("utf8 help");
    assert!(
        help_str.contains("(1..=64)") && !help_str.contains("0 = unlimited"),
        "expected updated --pool help range in: {help_str}"
    );

    let tmp = tempfile::tempdir().expect("tempdir");
    let untouched_data_dir = tmp.path().join("untouched_state");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
    let closed_port = listener.local_addr().expect("addr").port();
    drop(listener);

    let _out = tdln_cmd()
        .args(["update", "--dry-run"])
        .env("HOME", tmp.path())
        .env("TDLN_DATA_DIR", &untouched_data_dir)
        .env(
            "TDLN_UPDATE_BASE_URL",
            format!("http://127.0.0.1:{closed_port}"),
        )
        .output()
        .expect("run update --dry-run");
    assert!(
        !untouched_data_dir.exists(),
        "tdl update should not initialize user data_dir SQLite DB"
    );
}

#[test]
fn help_does_not_print_proxy_credentials_from_env() {
    let out = tdln_cmd()
        .args(["dl", "--help"])
        .env("TDLN_PROXY", "socks5://user:hunter2@127.0.0.1:1080")
        .output()
        .expect("run tdln dl --help");
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    // clap may wrap the help text mid-tag, so compare with whitespace collapsed.
    let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains("[env: TDLN_PROXY]"), "{help}");
    assert!(!help.contains("hunter2"), "{help}");
}

#[test]
fn unparsable_proxy_is_a_usage_error_from_the_flag_and_the_env() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run = |args: &[&str], env: &[(&str, &str)]| {
        let mut cmd = tdln_cmd();
        cmd.args(args)
            .env("HOME", tmp.path())
            .env("TDLN_DATA_DIR", tmp.path())
            .env("TDLN_NO_SYSTEM_PROXY", "1");
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.output().expect("run tdln with a bad proxy")
    };
    for out in [
        run(&["--proxy", "http://", "account", "ls"], &[]),
        run(&["account", "ls"], &[("TDLN_PROXY", "http://")]),
    ] {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{stderr}");
        assert!(stderr.contains("invalid proxy URL"), "{stderr}");
        assert!(!stderr.contains("direct connection"), "{stderr}");
    }
}

#[test]
fn storage_path_is_ignored_with_a_warning_and_the_database_stays_in_the_data_dir() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let elsewhere = tmp.path().join("elsewhere").join("tdln.sqlite");
    let spec = format!("type=sqlite,path={}", elsewhere.display());
    let out = tdln_cmd()
        .args(["--storage", &spec, "account", "ls", "--json"])
        .env("HOME", tmp.path())
        .env("TDLN_DATA_DIR", &data_dir)
        .env("TDLN_NO_SYSTEM_PROXY", "1")
        .output()
        .expect("run tdln --storage path=");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let stdout: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("stdout stays clean JSON");
    assert!(stdout.is_array(), "{stdout}");
    assert!(
        stderr.contains("warning:")
            && stderr.contains("path=")
            && stderr.contains(&data_dir.display().to_string())
            && stderr.contains("TDLN_DATA_DIR"),
        "{stderr}"
    );
    assert!(data_dir.join("tdln.sqlite").exists());
    assert!(!elsewhere.exists() && !elsewhere.parent().expect("parent").exists());
}

#[test]
fn flags_override_their_env_variables_even_when_the_env_value_is_invalid() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run = |args: &[&str], env: &[(&str, &str)]| {
        let mut cmd = tdln_cmd();
        cmd.args(args)
            .env("HOME", tmp.path())
            .env("TDLN_DATA_DIR", tmp.path())
            .env("TDLN_NO_SYSTEM_PROXY", "1");
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("run tdln");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    // The flag wins, so the out-of-range variable is never looked at.
    let (code, stderr) = run(&["-t", "8", "account", "ls"], &[("TDLN_THREADS", "100")]);
    assert_eq!(code, Some(0), "{stderr}");
    let (code, stderr) = run(&["--ns", "work", "account", "ls"], &[("TDLN_NS", "../x")]);
    assert_eq!(code, Some(0), "{stderr}");
    // Without the flag the variable is used, and validated.
    let (code, stderr) = run(&["account", "ls"], &[("TDLN_THREADS", "100")]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("threads must be in 1..=64"), "{stderr}");
    let (code, stderr) = run(&["account", "ls"], &[("TDLN_STORAGE", "bolt")]);
    assert_eq!(code, Some(2), "{stderr}");
    // Boolean variables take the spellings docs/cli.md lists, like every other boolean
    // variable, and nothing else.
    for value in ["1", "Yes", "on", "0", "off", "FALSE"] {
        let (code, stderr) = run(&["account", "ls"], &[("TDLN_DEBUG", value)]);
        assert_eq!(code, Some(0), "TDLN_DEBUG={value}: {stderr}");
    }
    for value in ["y", "n", "t", "f"] {
        let (code, stderr) = run(&["account", "ls"], &[("TDLN_DEBUG", value)]);
        assert_eq!(code, Some(2), "TDLN_DEBUG={value}: {stderr}");
    }
}

/// `TDLN_DISABLE_KEYRING` takes the boolean spellings every `TDLN_*` variable takes and
/// rejects the rest. An empty `DBUS_SESSION_BUS_ADDRESS` keeps every run on the file vault,
/// so the OS keychain is never probed; the reported reason shows which rule chose it.
#[test]
fn disable_keyring_reads_every_documented_boolean_spelling() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let doctor = |value: &str| {
        tdln_cmd()
            .args(["doctor", "--json"])
            .env("HOME", tmp.path())
            .env("TDLN_DATA_DIR", tmp.path())
            .env("TDLN_MTPROTO_ENDPOINT", "127.0.0.1:9")
            .env("TDLN_NO_SYSTEM_PROXY", "1")
            .env("DBUS_SESSION_BUS_ADDRESS", "")
            .env("TDLN_DISABLE_KEYRING", value)
            .output()
            .expect("run tdln doctor")
    };
    for (value, set) in [("on", true), ("Yes", true), ("off", false), ("0", false)] {
        let out = doctor(value);
        assert_eq!(out.status.code(), Some(0), "{value}: {out:?}");
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("doctor json");
        let reason = report["secrets"]["fallback_reason"]
            .as_str()
            .unwrap_or_default();
        assert_eq!(
            reason.contains("TDLN_DISABLE_KEYRING"),
            set,
            "{value}: {reason}"
        );
    }
    let out = doctor("maybe");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("TDLN_DISABLE_KEYRING"),
        "{out:?}"
    );
}

/// `--debug` logs share stderr with the human output, so they follow the same color rule:
/// no ANSI escapes when stderr is not a terminal.
#[test]
fn debug_logs_on_a_piped_stderr_carry_no_color_codes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tdln_cmd()
        .args(["--debug", "doctor"])
        .env("HOME", tmp.path())
        .env("TDLN_DATA_DIR", tmp.path())
        // Keep doctor's DC probe on a closed local port instead of a real DC.
        .env("TDLN_MTPROTO_ENDPOINT", "127.0.0.1:9")
        .env("TDLN_NO_SYSTEM_PROXY", "1")
        // The widest filter, so some log line is written whatever the probes do.
        .env("RUST_LOG", "trace")
        .env("TERM", "xterm-256color")
        .env_remove("NO_COLOR")
        .output()
        .expect("run tdln --debug doctor");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(!stderr.trim().is_empty(), "no log lines reached stderr");
    assert!(
        !stderr.contains('\u{1b}'),
        "ANSI escapes in a piped stderr: {stderr:?}"
    );
}

/// Pins the bytes of machine output: `--json` is pretty-printed with a final newline and
/// `--jsonl` is one compact line.
#[test]
fn json_and_jsonl_output_keep_their_exact_bytes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run = |args: &[&str]| {
        let out = tdln_cmd()
            .args(args)
            .env("HOME", tmp.path())
            .env("TDLN_DATA_DIR", tmp.path())
            .output()
            .expect("run tdln");
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).expect("utf8 stdout")
    };

    let (version, os, arch) = (
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    let repo = "https://github.com/beautifulrem/tdl-next";
    assert_eq!(
        run(&["version", "--jsonl"]),
        format!(
            r#"{{"name":"tdln","version":"{version}","os":"{os}","arch":"{arch}","repository":"{repo}"}}"#
        ) + "\n"
    );
    assert_eq!(
        run(&["version", "--json"]),
        format!(
            "{{\n  \"name\": \"tdln\",\n  \"version\": \"{version}\",\n  \"os\": \"{os}\",\n  \"arch\": \"{arch}\",\n  \"repository\": \"{repo}\"\n}}\n"
        )
    );

    let line = run(&["ext", "ls", "--jsonl"]);
    let value: serde_json::Value =
        serde_json::from_str(line.strip_suffix('\n').expect("newline-terminated")).expect("json");
    assert!(!line.trim_end().contains('\n'), "one line: {line}");
    assert_eq!(line, format!("{value}\n"));
    assert_eq!(
        run(&["ext", "ls", "--json"]),
        serde_json::to_string_pretty(&value).expect("pretty") + "\n"
    );
}

/// `login -T code` on an account with a 2FA password prints the password hint on stderr,
/// reads the password after the code, and prints the login receipt or JSON summary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_login_with_a_two_factor_password_shows_the_hint_and_signs_in() {
    use std::io::Write as _;
    use std::process::Stdio;

    let cluster = tdl_testkit::MockTelegramCluster::start().await;
    cluster
        .configure_auth(|cfg| {
            cfg.require_2fa = true;
            cfg.srp_password = Some(b"hunter2".to_vec());
            cfg.srp_hint = Some("pet name".to_string());
        })
        .await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let login = |extra: &[&str]| {
        let mut child = tdln_cmd()
            .args(["login", "-T", "code"])
            .args(extra)
            .env("HOME", tmp.path())
            .env("TDLN_DATA_DIR", tmp.path())
            .env(
                "TDLN_MTPROTO_ENDPOINT",
                cluster.dc1_primary.addr.to_string(),
            )
            .env("TDLN_TEST_DC_PUBKEY", cluster.dc_public_key_pem())
            .env("TDLN_TEST_CDN_PUBKEY", cluster.cdn_public_key_pem())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn tdln login");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(b"+1234567890\n12345\nhunter2\n")
            .expect("write login answers");
        let out = child.wait_with_output().expect("wait login");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{stderr}");
        assert!(stderr.contains("2FA password hint: pet name"), "{stderr}");
        String::from_utf8(out.stdout).expect("utf8 stdout")
    };

    assert_eq!(
        login(&[]),
        "Logged in to namespace 'default' · user 42001 · @mock_user · home DC 1\n"
    );
    let summary: serde_json::Value =
        serde_json::from_str(&login(&["-n", "second", "--jsonl"])).expect("json summary");
    assert_eq!(
        summary,
        serde_json::json!({
            "namespace": "second",
            "user_id": 42001,
            "username": "mock_user",
            "home_dc": 1,
            "method": "code",
        })
    );
}

#[test]
fn root_version_flags_print_version_and_exit_zero() {
    let expected = format!("tdln {}\n", env!("CARGO_PKG_VERSION"));
    for flag in ["--version", "-V"] {
        let out = tdln_cmd()
            .arg(flag)
            .output()
            .expect("run tdln version flag");
        assert_eq!(out.status.code(), Some(0), "{flag}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected, "{flag}");
        assert!(
            out.stderr.is_empty(),
            "{flag} stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn doctor_strict_reflects_health_in_exit_code_while_keeping_output() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_doctor = |endpoint: &str, args: &[&str]| {
        tdln_cmd()
            .args(args)
            .env("HOME", tmp.path())
            .env("TDLN_DATA_DIR", tmp.path())
            .env("TDLN_MTPROTO_ENDPOINT", endpoint)
            .env("TDLN_NO_SYSTEM_PROXY", "1")
            .env("TDLN_DISABLE_KEYRING", "1")
            .output()
            .expect("run tdln doctor")
    };

    let default_out = run_doctor("127.0.0.1:9", &["doctor", "--json"]);
    assert_eq!(default_out.status.code(), Some(0), "{default_out:?}");

    let strict_json = run_doctor("127.0.0.1:9", &["doctor", "--strict", "--json"]);
    assert_eq!(strict_json.status.code(), Some(1), "{strict_json:?}");
    let report: serde_json::Value =
        serde_json::from_slice(&strict_json.stdout).expect("valid doctor json");
    assert_eq!(report["healthy"], serde_json::Value::Bool(false));
    assert!(
        strict_json.stderr.is_empty(),
        "stderr should stay quiet: {}",
        String::from_utf8_lossy(&strict_json.stderr)
    );

    let strict_text = run_doctor("127.0.0.1:9", &["doctor", "--strict", "--no-color"]);
    assert_eq!(strict_text.status.code(), Some(1), "{strict_text:?}");
    let stdout = String::from_utf8_lossy(&strict_text.stdout);
    assert!(stdout.contains("Status: WARN"), "{stdout}");

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe listener");
    let addr = listener.local_addr().expect("listener addr").to_string();
    let healthy_out = run_doctor(&addr, &["doctor", "--strict", "--json"]);
    drop(listener);
    assert_eq!(healthy_out.status.code(), Some(0), "{healthy_out:?}");
    let healthy_report: serde_json::Value =
        serde_json::from_slice(&healthy_out.stdout).expect("valid healthy doctor json");
    assert_eq!(healthy_report["healthy"], serde_json::Value::Bool(true));
}

#[test]
fn doctor_proxy_mode_skips_direct_mtproto_probe() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind proxy listener");
    let proxy_addr = listener.local_addr().expect("proxy addr");
    let out = tdln_cmd()
        .args([
            "--proxy",
            &format!("socks5://{proxy_addr}"),
            "doctor",
            "--strict",
            "--json",
        ])
        .env("HOME", tmp.path())
        .env("TDLN_DATA_DIR", tmp.path())
        .env("TDLN_MTPROTO_ENDPOINT", "127.0.0.1:9")
        .env("TDLN_NO_SYSTEM_PROXY", "1")
        .env("TDLN_DISABLE_KEYRING", "1")
        .output()
        .expect("run tdln doctor through proxy");
    drop(listener);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("doctor json");
    assert_eq!(report["healthy"], serde_json::Value::Bool(true));
    assert!(report["network_probe"]["mtproto_endpoint"].is_null());
    assert_eq!(
        report["network_probe"]["proxy_endpoint"]["reachable"],
        serde_json::Value::Bool(true)
    );
}

#[test]
fn backup_and_recover_accept_passphrase_from_env_and_hide_it_from_help() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src_dir = tmp.path().join("src");
    let dst_dir = tmp.path().join("dst");
    let enc_file = tmp.path().join("archive.backup.tdln.enc");
    let secret = "env-backup-s3cr3t-pass";

    for sub in ["backup", "recover"] {
        let help = tdln_cmd()
            .args([sub, "--help"])
            .env("TDLN_BACKUP_PASSPHRASE", secret)
            .output()
            .expect("run help");
        assert!(help.status.success(), "{sub} --help: {help:?}");
        let stdout = String::from_utf8_lossy(&help.stdout);
        assert!(stdout.contains("TDLN_BACKUP_PASSPHRASE"), "{stdout}");
        assert!(
            !stdout.contains(secret),
            "{sub} --help leaked TDLN_BACKUP_PASSPHRASE value"
        );
    }

    let bk = tdln_cmd()
        .args(["backup", "-d", enc_file.to_str().expect("utf8"), "--json"])
        .env("HOME", tmp.path())
        .env("TDLN_DATA_DIR", &src_dir)
        .env("TDLN_DISABLE_KEYRING", "1")
        .env("TDLN_BACKUP_PASSPHRASE", secret)
        .output()
        .expect("run tdln backup");
    assert_eq!(bk.status.code(), Some(0), "{bk:?}");
    let bk_json: serde_json::Value = serde_json::from_slice(&bk.stdout).expect("backup json");
    assert_eq!(bk_json["encrypted"], serde_json::Value::Bool(true));

    let rec = tdln_cmd()
        .args(["recover", "-f", enc_file.to_str().expect("utf8"), "--json"])
        .env("HOME", tmp.path())
        .env("TDLN_DATA_DIR", &dst_dir)
        .env("TDLN_DISABLE_KEYRING", "1")
        .env("TDLN_BACKUP_PASSPHRASE", secret)
        .output()
        .expect("run tdln recover");
    assert_eq!(rec.status.code(), Some(0), "{rec:?}");
    let rec_json: serde_json::Value = serde_json::from_slice(&rec.stdout).expect("recover json");
    assert!(rec_json["namespaces_imported"].is_array(), "{rec_json}");

    // An empty TDLN_BACKUP_PASSPHRASE fails closed with Usage (2) instead of silently writing plaintext.
    let empty_env_path = tmp.path().join("should-not-exist.backup.tdln");
    let empty_bk = tdln_cmd()
        .args([
            "backup",
            "-d",
            empty_env_path.to_str().expect("utf8"),
            "--json",
        ])
        .env("HOME", tmp.path())
        .env("TDLN_DATA_DIR", &src_dir)
        .env("TDLN_DISABLE_KEYRING", "1")
        .env("TDLN_BACKUP_PASSPHRASE", "")
        .output()
        .expect("run tdln backup with empty TDLN_BACKUP_PASSPHRASE");
    assert_eq!(empty_bk.status.code(), Some(2), "{empty_bk:?}");
    assert!(!empty_env_path.exists());
    assert!(
        String::from_utf8_lossy(&empty_bk.stderr).contains("TDLN_BACKUP_PASSPHRASE"),
        "{empty_bk:?}"
    );

    // Non-TTY recover on an encrypted archive without a passphrase fails fast with Usage (2).
    let no_pass_rec = tdln_cmd()
        .args(["recover", "-f", enc_file.to_str().expect("utf8"), "--json"])
        .env("HOME", tmp.path())
        .env("TDLN_DATA_DIR", tmp.path().join("dst2"))
        .env("TDLN_DISABLE_KEYRING", "1")
        .env_remove("TDLN_BACKUP_PASSPHRASE")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run tdln recover without passphrase on non-TTY");
    assert_eq!(no_pass_rec.status.code(), Some(2), "{no_pass_rec:?}");
    assert!(
        String::from_utf8_lossy(&no_pass_rec.stderr).contains("TDLN_BACKUP_PASSPHRASE"),
        "{no_pass_rec:?}"
    );

    // Desktop-only flags under -T qr / -T code fail fast with Usage (2).
    let bad_login = tdln_cmd()
        .args(["login", "-T", "qr", "--logout-desktop"])
        .env("HOME", tmp.path())
        .env("TDLN_DATA_DIR", tmp.path().join("login_check"))
        .output()
        .expect("run tdln login -T qr --logout-desktop");
    assert_eq!(bad_login.status.code(), Some(2), "{bad_login:?}");
    assert!(
        String::from_utf8_lossy(&bad_login.stderr).contains("-T desktop"),
        "{bad_login:?}"
    );
}

#[test]
fn doctor_preserves_configured_ntp_server_under_inspect_bootstrap() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tdln_cmd()
        .args(["--ntp", "time.example.invalid", "doctor", "--json"])
        .env("HOME", tmp.path())
        .env("TDLN_DATA_DIR", tmp.path())
        .env("TDLN_MTPROTO_ENDPOINT", "127.0.0.1:9")
        .env("TDLN_NO_SYSTEM_PROXY", "1")
        .env("TDLN_DISABLE_KEYRING", "1")
        .output()
        .expect("run tdln --ntp doctor --json");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("doctor json");
    assert_eq!(report["config"]["ntp_server"], "time.example.invalid");
    assert_eq!(report["ntp"]["configured_server"], "time.example.invalid");
    // Without `--ntp-probe`, Inspect must not issue an unsolicited UDP probe.
    assert!(report["ntp"]["probe_server"].is_null());
}
