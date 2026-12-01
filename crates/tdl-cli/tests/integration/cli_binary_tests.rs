use clap::CommandFactory;

use tdl_cli::cli::Cli;
use tdl_cli::parse_cli_from;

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
            parse_cli_from(args.iter().copied()).is_err(),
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
    assert!(parse_cli_from(["tdln", "up", "-p", "a.txt", "-c", "testchat", "--topic=0"]).is_ok());
    assert!(
        parse_cli_from([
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
    assert!(parse_cli_from(["tdln", "chat", "export", "-c", "testchat", "--topic=0"]).is_ok());
}

#[test]
fn extension_subcommands_honor_json_and_jsonl_output_contracts() {
    let tmp = tempfile::tempdir().expect("tempdir");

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
