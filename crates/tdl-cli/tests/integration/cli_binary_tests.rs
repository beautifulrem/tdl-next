use clap::{CommandFactory, Parser};

use tdl_cli::cli::Cli;

use crate::common::{login_mock_cluster, tdln_cmd, tdln_with_data};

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
        let out = tdln_with_data(tmp.path(), tmp.path())
            .args(&args)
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
        let mut cmd = tdln_with_data(tmp.path(), tmp.path());
        cmd.args(["doctor", "--json"]);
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
    let tmp = tempfile::tempdir().expect("tempdir");
    for (command, flag) in [
        (&["up", "-p", "a.txt", "-c", "testchat"][..], "--topic"),
        (
            &[
                "forward",
                "--from",
                "https://t.me/testchat/1",
                "--to",
                "testchat",
            ],
            "--topic",
        ),
        (
            &["chat", "export", "-c", "testchat", "-o", "out.json"],
            "--topic",
        ),
        (
            &["chat", "export", "-c", "testchat", "-o", "out.json"],
            "--reply",
        ),
    ] {
        let joined = format!("{flag}=-1");
        for tail in [&[joined.as_str()][..], &[flag, "-1"]] {
            let args = command.iter().chain(tail).copied();
            assert!(
                Cli::try_parse_from(std::iter::once("tdln").chain(args.clone())).is_err(),
                "{command:?} {tail:?}"
            );
            let out = tdln_with_data(tmp.path(), tmp.path())
                .args(args)
                .output()
                .expect("run tdln with negative value");
            assert_eq!(
                out.status.code(),
                Some(2),
                "{command:?} {tail:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        // Zero is accepted for compatibility with an omitted flag.
        let zero = format!("{flag}=0");
        assert!(
            Cli::try_parse_from(
                std::iter::once("tdln")
                    .chain(command.iter().copied())
                    .chain([zero.as_str()])
            )
            .is_ok()
        );
    }
}

#[test]
fn extension_subcommands_honor_json_and_jsonl_output_contracts() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("extensions/tdl-foo"))
        .expect("create legacy extension");

    for (args, expected_code, expected_action, expect_blocked) in [
        (
            vec!["ext", "install", "--dry-run", "owner/repo", "--json"],
            1,
            "install",
            true,
        ),
        (
            vec!["ext", "install", "owner/repo", "--json"],
            1,
            "install",
            true,
        ),
        (
            vec!["ext", "upgrade", "--dry-run", "--jsonl"],
            1,
            "upgrade",
            true,
        ),
        (
            vec!["ext", "remove", "--dry-run", "foo", "--jsonl"],
            0,
            "remove",
            false,
        ),
    ] {
        let out = tdln_with_data(tmp.path(), tmp.path())
            .args(&args)
            .arg("--json-errors")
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
        assert_eq!(parsed["dry_run"], args.contains(&"--dry-run"));
        if expect_blocked {
            assert_eq!(parsed["blocked"], true);
            assert_eq!(parsed["execution_blocked"], true);
            let error: serde_json::Value =
                serde_json::from_slice(&out.stderr).expect("one structured error");
            assert_eq!(error["code"], "blocked");
            assert_eq!(error["exit_code"], 1);
        } else {
            assert!(out.stderr.is_empty());
            assert_eq!(parsed["removed"], false);
        }
    }

    for (args, expected_snippet) in [
        (
            vec!["ext", "install", "--dry-run", "owner/repo"],
            "[dry-run] Extension install is blocked/deprecated",
        ),
        (
            vec!["ext", "upgrade", "--dry-run"],
            "[dry-run] Extension upgrade is blocked/deprecated",
        ),
    ] {
        let out = tdln_with_data(tmp.path(), tmp.path())
            .args(&args)
            .output()
            .expect("run ext plain-text dry-run");
        assert_eq!(
            out.status.code(),
            Some(1),
            "expected exit 1 for {args:?}: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(expected_snippet),
            "expected preview notice in stdout for {args:?}, got: {stdout:?}"
        );
        assert!(
            out.stderr.is_empty(),
            "expected empty stderr for plain-text dry-run {args:?}, got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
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

    let _out = tdln_with_data(tmp.path(), &untouched_data_dir)
        .args(["update", "--dry-run"])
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

/// `--debug` logs share stderr with the human output, so they follow the same color rule:
/// no ANSI escapes when stderr is not a terminal.
#[test]
fn debug_logs_on_a_piped_stderr_carry_no_color_codes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tdln_with_data(tmp.path(), tmp.path())
        .args(["--debug", "doctor"])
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
        let out = tdln_with_data(tmp.path(), tmp.path())
            .args(args)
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

/// `tdln mcp` stops a command through the end of its stdin, because Windows cannot send a
/// signal to another process.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_of_the_mcp_server_stops_with_its_stdin() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let cluster = tdl_testkit::MockTelegramCluster::start().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    login_mock_cluster(&cluster, tmp.path(), tmp.path());
    // This server takes the connection and never answers.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let endpoint = silent.local_addr().expect("address").to_string();
    let mut command = tdln_with_data(tmp.path(), tmp.path())
        .args(["chat", "ls"])
        .env("TDLN_STOP_WITH_STDIN", "1")
        .env("TDLN_MTPROTO_ENDPOINT", endpoint)
        .env("TDLN_TEST_DC_PUBKEY", cluster.dc_public_key_pem())
        .env("TDLN_TEST_CDN_PUBKEY", cluster.cdn_public_key_pem())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn tdln chat ls");
    let _connection = silent.accept().expect("connection");
    assert!(command.try_wait().expect("state").is_none());

    drop(command.stdin.take());
    let start = Instant::now();
    let status = loop {
        if let Some(status) = command.try_wait().expect("state") {
            break status;
        }
        if start.elapsed() > Duration::from_secs(10) {
            command.kill().expect("kill");
            panic!("the command still runs");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(143));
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
        let mut child = tdln_with_data(tmp.path(), tmp.path())
            .args(["login", "-T", "code"])
            .args(extra)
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
        tdln_with_data(tmp.path(), tmp.path())
            .args(args)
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
    let out = tdln_with_data(tmp.path(), tmp.path())
        .args([
            "--proxy",
            &format!("socks5://{proxy_addr}"),
            "doctor",
            "--strict",
            "--json",
        ])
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

    let bk = tdln_with_data(tmp.path(), &src_dir)
        .args(["backup", "-d", enc_file.to_str().expect("utf8"), "--json"])
        .env("TDLN_DISABLE_KEYRING", "1")
        .env("TDLN_BACKUP_PASSPHRASE", secret)
        .output()
        .expect("run tdln backup");
    assert_eq!(bk.status.code(), Some(0), "{bk:?}");
    let bk_json: serde_json::Value = serde_json::from_slice(&bk.stdout).expect("backup json");
    assert_eq!(bk_json["encrypted"], serde_json::Value::Bool(true));

    let rec = tdln_with_data(tmp.path(), &dst_dir)
        .args(["recover", "-f", enc_file.to_str().expect("utf8"), "--json"])
        .env("TDLN_DISABLE_KEYRING", "1")
        .env("TDLN_BACKUP_PASSPHRASE", secret)
        .output()
        .expect("run tdln recover");
    assert_eq!(rec.status.code(), Some(0), "{rec:?}");
    let rec_json: serde_json::Value = serde_json::from_slice(&rec.stdout).expect("recover json");
    assert!(rec_json["namespaces_imported"].is_array(), "{rec_json}");

    // An empty TDLN_BACKUP_PASSPHRASE fails closed with Usage (2) instead of silently writing plaintext.
    let empty_env_path = tmp.path().join("should-not-exist.backup.tdln");
    let empty_bk = tdln_with_data(tmp.path(), &src_dir)
        .args([
            "backup",
            "-d",
            empty_env_path.to_str().expect("utf8"),
            "--json",
        ])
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
    let no_pass_rec = tdln_with_data(tmp.path(), tmp.path().join("dst2"))
        .args(["recover", "-f", enc_file.to_str().expect("utf8"), "--json"])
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
    let bad_login = tdln_with_data(tmp.path(), tmp.path().join("login_check"))
        .args(["login", "-T", "qr", "--logout-desktop"])
        .output()
        .expect("run tdln login -T qr --logout-desktop");
    assert_eq!(bad_login.status.code(), Some(2), "{bad_login:?}");
    assert!(
        String::from_utf8_lossy(&bad_login.stderr).contains("-T desktop"),
        "{bad_login:?}"
    );
}

#[test]
fn recover_replace_corrupt_cli_quarantines_corrupt_stores_and_hints_without_flag() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src_dir = tmp.path().join("src");
    let enc_file = tmp.path().join("accounts.backup.tdln.enc");
    let secret = "cli-recover-pass-123";

    // Seed and back up through the same scrubbed CLI environment. A
    // developer's vault settings must never affect either subprocess.
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let cluster = rt.block_on(tdl_testkit::MockTelegramCluster::start());
    std::fs::create_dir_all(&src_dir).expect("mkdir src");
    login_mock_cluster(&cluster, tmp.path(), &src_dir);
    let bk = tdln_with_data(tmp.path(), &src_dir)
        .args(["backup", "-d", enc_file.to_str().expect("utf8"), "--json"])
        .env("TDLN_DISABLE_KEYRING", "1")
        .env("TDLN_BACKUP_PASSPHRASE", secret)
        .output()
        .expect("run tdln backup");
    assert_eq!(bk.status.code(), Some(0), "{bk:?}");

    let write_corrupt = |path: &std::path::Path, bytes: &[u8]| {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, bytes).expect("write corrupt");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod 0600");
        }
    };
    let quarantine_dirs = |dir: &std::path::Path| -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|s| s.starts_with("corrupt-"))
            })
            .collect()
    };

    // A correct backup passphrase cannot substitute for the local vault passphrase.
    let protected = tmp.path().join("protected");
    let restore = |pass: Option<&str>| {
        let mut cmd = tdln_with_data(tmp.path(), &protected);
        cmd.args([
            "recover",
            "--replace-corrupt",
            "-f",
            enc_file.to_str().expect("path"),
        ])
        .env("TDLN_DISABLE_KEYRING", "1")
        .env("TDLN_BACKUP_PASSPHRASE", secret)
        .env_remove("TDLN_VAULT_PASSPHRASE");
        if let Some(value) = pass {
            cmd.env("TDLN_VAULT_PASSPHRASE", value);
        }
        cmd.output().expect("restore")
    };
    let seed = restore(Some("local-test-vault"));
    assert!(seed.status.success(), "{seed:?}");
    let vault = protected.join("vault.enc");
    let before = std::fs::read(&vault).expect("vault");
    let wrong = restore(Some("incorrect-test-passphrase"));
    assert_eq!(wrong.status.code(), Some(5), "{wrong:?}");
    assert!(!String::from_utf8_lossy(&wrong.stderr).contains("--replace-corrupt"));
    assert!(quarantine_dirs(&protected).is_empty());
    assert_eq!(std::fs::read(&vault).expect("vault"), before);

    // A damaged encrypted body and a wrong passphrase are ambiguous.
    // Preserve the original bytes even with the correct local passphrase.
    let damaged = &before[..before.len() - 1];
    write_corrupt(&vault, damaged);
    let auth_failure = restore(Some("local-test-vault"));
    assert_eq!(auth_failure.status.code(), Some(5), "{auth_failure:?}");
    assert!(!String::from_utf8_lossy(&auth_failure.stderr).contains("--replace-corrupt"));
    assert!(quarantine_dirs(&protected).is_empty());
    assert_eq!(std::fs::read(&vault).expect("damaged vault"), damaged);
    write_corrupt(&vault, &before);

    // A later error must name any files already moved. Leave the original
    // vault intact and retain the damaged database in its recovery folder.
    let db = protected.join("tdln.sqlite");
    write_corrupt(&db, b"bad local database");
    let failed = restore(None);
    assert_eq!(failed.status.code(), Some(5), "{failed:?}");
    let dirs = quarantine_dirs(&protected);
    assert_eq!(dirs.len(), 1, "{failed:?}");
    let saved = dirs[0].join("tdln.sqlite");
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains(dirs[0].file_name().expect("dir").to_str().expect("path")),
        "{stderr}"
    );
    assert!(stderr.contains("tdln.sqlite"), "{stderr}");
    assert_eq!(
        std::fs::read(saved).expect("quarantined db"),
        b"bad local database"
    );
    assert_eq!(std::fs::read(&vault).expect("vault"), before);

    // 1. Both tdln.sqlite and vault.enc corrupted.
    let both_dir = tmp.path().join("both_corrupt");
    write_corrupt(&both_dir.join("tdln.sqlite"), b"not a database");
    write_corrupt(&both_dir.join("tdln.sqlite-wal"), b"bad wal");
    write_corrupt(&both_dir.join("vault.enc"), b"bad vault bytes");

    // Default recover without --replace-corrupt exits 5 with actionable hint.
    let fail_no_flag = tdln_with_data(tmp.path(), &both_dir)
        .args(["recover", "-f", enc_file.to_str().expect("utf8")])
        .env("TDLN_DISABLE_KEYRING", "1")
        .env("TDLN_BACKUP_PASSPHRASE", secret)
        .output()
        .expect("run recover without --replace-corrupt");
    assert_eq!(fail_no_flag.status.code(), Some(5), "{fail_no_flag:?}");
    let stderr = String::from_utf8_lossy(&fail_no_flag.stderr);
    assert!(stderr.contains("--replace-corrupt"), "{stderr}");
    assert!(stderr.contains("TDLN_VAULT_PASSPHRASE"), "{stderr}");
    assert!(quarantine_dirs(&both_dir).is_empty());

    // Wrong backup passphrase with --replace-corrupt exits 5 and creates no quarantine dir.
    let fail_wrong_pass = tdln_with_data(tmp.path(), &both_dir)
        .args([
            "recover",
            "--replace-corrupt",
            "-f",
            enc_file.to_str().expect("utf8"),
        ])
        .env("TDLN_DISABLE_KEYRING", "1")
        .env("TDLN_BACKUP_PASSPHRASE", "wrong-passphrase")
        .output()
        .expect("run recover --replace-corrupt with wrong passphrase");
    assert_eq!(
        fail_wrong_pass.status.code(),
        Some(5),
        "{fail_wrong_pass:?}"
    );
    assert!(quarantine_dirs(&both_dir).is_empty());

    // Recover with --replace-corrupt succeeds, quarantines all corrupt files into one 0o700 dir,
    // and prints quarantined paths.
    let ok_both = tdln_with_data(tmp.path(), &both_dir)
        .args([
            "recover",
            "--replace-corrupt",
            "-f",
            enc_file.to_str().expect("utf8"),
        ])
        .env("TDLN_DISABLE_KEYRING", "1")
        .env("TDLN_BACKUP_PASSPHRASE", secret)
        .output()
        .expect("run recover --replace-corrupt");
    assert_eq!(ok_both.status.code(), Some(0), "{ok_both:?}");
    let stdout = String::from_utf8_lossy(&ok_both.stdout);
    assert!(stdout.contains("Quarantined:"), "{stdout}");
    let q_dirs = quarantine_dirs(&both_dir);
    assert_eq!(q_dirs.len(), 1, "expected one quarantine dir: {q_dirs:?}");
    assert!(q_dirs[0].join("tdln.sqlite").is_file());
    assert!(q_dirs[0].join("tdln.sqlite-wal").is_file());
    assert!(q_dirs[0].join("vault.enc").is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&q_dirs[0])
                .expect("meta")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    // 2. Corrupt only vault.enc on the now-healthy dir: default exits 5 with hint; --replace-corrupt --json succeeds.
    write_corrupt(&both_dir.join("vault.enc"), b"corrupt-vault-only");
    let vault_fail = tdln_with_data(tmp.path(), &both_dir)
        .args(["recover", "-f", enc_file.to_str().expect("utf8")])
        .env("TDLN_DISABLE_KEYRING", "1")
        .env("TDLN_BACKUP_PASSPHRASE", secret)
        .output()
        .expect("run recover on corrupt vault without flag");
    assert_eq!(vault_fail.status.code(), Some(5), "{vault_fail:?}");
    let vault_stderr = String::from_utf8_lossy(&vault_fail.stderr);
    assert!(vault_stderr.contains("--replace-corrupt"), "{vault_stderr}");
    assert!(
        vault_stderr.contains("TDLN_VAULT_PASSPHRASE"),
        "{vault_stderr}"
    );

    let vault_ok = tdln_with_data(tmp.path(), &both_dir)
        .args([
            "recover",
            "--replace-corrupt",
            "-f",
            enc_file.to_str().expect("utf8"),
            "--json",
        ])
        .env("TDLN_DISABLE_KEYRING", "1")
        .env("TDLN_BACKUP_PASSPHRASE", secret)
        .output()
        .expect("run recover --replace-corrupt --json on corrupt vault");
    assert_eq!(vault_ok.status.code(), Some(0), "{vault_ok:?}");
    let rec_json: serde_json::Value = serde_json::from_slice(&vault_ok.stdout).expect("json");
    let quarantined = rec_json["quarantined_paths"]
        .as_array()
        .expect("quarantined_paths array");
    assert_eq!(quarantined.len(), 1, "{rec_json}");
    assert!(
        quarantined[0]
            .as_str()
            .expect("path str")
            .ends_with("vault.enc"),
        "{rec_json}"
    );
}

#[test]
fn doctor_preserves_configured_ntp_server_under_inspect_bootstrap() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tdln_with_data(tmp.path(), tmp.path())
        .args(["--ntp", "time.example.invalid", "doctor", "--json"])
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

#[cfg(feature = "mcp")]
#[test]
fn mcp_help_hides_global_options_and_runtime_still_rejects_them() {
    let tmp = tempfile::tempdir().expect("tempdir");

    let help = tdln_with_data(tmp.path(), tmp.path())
        .args(["mcp", "--help"])
        .output()
        .expect("run tdln mcp --help");
    assert_eq!(help.status.code(), Some(0), "{help:?}");
    let stdout = String::from_utf8(help.stdout).expect("utf8 help");
    assert!(
        !stdout.contains("Global Options"),
        "mcp --help should omit Global Options:\n{stdout}"
    );
    assert!(
        !stdout.contains("--debug") && !stdout.contains("--ns"),
        "mcp --help should not advertise global flags:\n{stdout}"
    );
    assert!(
        stdout.contains("--allow-send"),
        "mcp --help should list --allow-send:\n{stdout}"
    );
    assert!(
        stdout.contains("TDLN_*"),
        "mcp --help should direct users to TDLN_* env vars:\n{stdout}"
    );

    // Other subcommands must keep displaying Global Options.
    let dl_help = tdln_with_data(tmp.path(), tmp.path())
        .args(["download", "--help"])
        .output()
        .expect("run tdln download --help");
    assert_eq!(dl_help.status.code(), Some(0), "{dl_help:?}");
    let dl_stdout = String::from_utf8(dl_help.stdout).expect("utf8 download help");
    assert!(
        dl_stdout.contains("Global Options"),
        "download --help should retain Global Options:\n{dl_stdout}"
    );

    for args in [&["mcp", "--debug"][..], &["-n", "work", "mcp"][..]] {
        let out = tdln_with_data(tmp.path(), tmp.path())
            .args(args)
            .output()
            .expect("run tdln mcp with global flag");
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {args:?}, got {out:?}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("TDLN_*"),
            "expected TDLN_* guidance for {args:?}, got: {stderr}"
        );
    }
}

#[cfg(unix)]
#[test]
fn preflight_reader_accepts_only_the_expected_file() -> std::io::Result<()> {
    use std::os::unix::{fs::MetadataExt, process::CommandExt};
    let tmp = tempfile::tempdir()?;
    let original = tmp.path().join("db");
    let other = tmp.path().join("other");
    std::fs::write(&original, b"expected")?;
    std::fs::write(&other, b"different")?;
    let expected = original.metadata()?;
    let read = |path: &std::path::Path| {
        tdln_cmd()
            .arg0("tdln-sqlite-prefix-reader")
            .arg("3")
            .arg(expected.dev().to_string())
            .arg(expected.ino().to_string())
            .stdin(std::fs::File::open(path)?)
            .output()
    };
    let ok = read(&original)?;
    assert!(ok.status.success());
    assert_eq!(ok.stdout, b"exp");
    let changed = read(&other)?;
    assert!(!changed.status.success());
    assert!(changed.stdout.is_empty());
    Ok(())
}

#[test]
fn future_schema_v5_doctor_reports_degraded_health_and_leaves_db_untouched() {
    let tmp = tempfile::tempdir().expect("tempdir");

    // Bootstrap a real SQLite database via doctor, then switch header to DELETE mode + user_version=5.
    let init = tdln_with_data(tmp.path(), tmp.path())
        .args(["doctor", "--json"])
        .env("TDLN_MTPROTO_ENDPOINT", "127.0.0.1:9")
        .output()
        .expect("init doctor");
    assert_eq!(init.status.code(), Some(0), "{init:?}");

    let db_path = tmp.path().join("tdln.sqlite");
    let mut db_bytes = std::fs::read(&db_path).expect("read tdln.sqlite");
    assert!(db_bytes.len() >= 100, "valid sqlite header");
    // SQLite header offsets: 18/19 = legacy/DELETE journal format (1, 1); 60..64 = user_version (BE u32).
    db_bytes[18] = 1;
    db_bytes[19] = 1;
    db_bytes[60..64].copy_from_slice(&(tdl_storage::LATEST_SCHEMA_VERSION + 1).to_be_bytes());
    std::fs::write(&db_path, &db_bytes).expect("write v5 sqlite");
    let _ = std::fs::remove_file(tmp.path().join("tdln.sqlite-wal"));
    let _ = std::fs::remove_file(tmp.path().join("tdln.sqlite-shm"));

    // Normal command (account ls) must exit 5 with upgrade/recover guidance and leave bytes untouched.
    let acct = tdln_with_data(tmp.path(), tmp.path())
        .args(["account", "ls"])
        .output()
        .expect("run account ls on v5");
    assert_eq!(acct.status.code(), Some(5), "{acct:?}");
    let acct_stderr = String::from_utf8_lossy(&acct.stderr);
    let acct_lower = acct_stderr.to_ascii_lowercase();
    assert!(
        !acct_lower.contains("integrity check failed"),
        "{acct_stderr}"
    );
    assert!(!acct_lower.contains("corrupted"), "{acct_stderr}");
    assert!(acct_stderr.contains("tdln recover"), "{acct_stderr}");
    assert_eq!(
        std::fs::read(&db_path).expect("read db after account ls"),
        db_bytes,
        "account ls must not mutate future-schema tdln.sqlite"
    );
    assert!(!tmp.path().join("tdln.sqlite-wal").exists());
    assert!(!tmp.path().join("tdln.sqlite-shm").exists());

    // `tdln doctor` (text) must exit 0, report WARN + schema v5 + recover hint, and not mutate files.
    let doc_text = tdln_with_data(tmp.path(), tmp.path())
        .args(["doctor"])
        .output()
        .expect("run doctor text on v5");
    assert_eq!(doc_text.status.code(), Some(0), "{doc_text:?}");
    let text_out = String::from_utf8(doc_text.stdout).expect("utf8 stdout");
    assert!(text_out.contains("Status: WARN"), "{text_out}");
    assert!(
        text_out.contains(&format!(
            "schema=v{}",
            tdl_storage::LATEST_SCHEMA_VERSION + 1
        )),
        "{text_out}"
    );
    assert!(text_out.contains("tdln recover"), "{text_out}");

    // `tdln doctor --json` must exit 0 and emit healthy=false with schema_version=5.
    let mut doctor = tdln_with_data(tmp.path(), tmp.path());
    #[cfg(unix)]
    {
        // A standalone tdln must not depend on utilities from the user's PATH.
        use std::os::unix::fs::PermissionsExt;
        let head = tmp.path().join("head");
        std::fs::write(&head, b"#!/bin/sh\nexit 1\n").expect("write stub");
        std::fs::set_permissions(&head, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        doctor.env("PATH", tmp.path());
    }
    let doc_json = doctor
        .args(["doctor", "--json"])
        .output()
        .expect("run doctor --json on v5");
    assert_eq!(doc_json.status.code(), Some(0), "{doc_json:?}");
    let parsed: serde_json::Value =
        serde_json::from_slice(&doc_json.stdout).expect("valid doctor json");
    assert_eq!(parsed["healthy"], false);
    assert_eq!(
        parsed["storage"]["schema_version"],
        tdl_storage::LATEST_SCHEMA_VERSION + 1
    );
    assert!(
        parsed["storage"]["integrity_check"].as_str().is_some_and(
            |s| s.contains("tdln recover") && !s.to_ascii_lowercase().contains("corrupt")
        ),
        "{parsed}"
    );

    // `tdln doctor --strict` must exit 1 (General) when unhealthy.
    let doc_strict = tdln_with_data(tmp.path(), tmp.path())
        .args(["doctor", "--strict"])
        .output()
        .expect("run doctor --strict on v5");
    assert_eq!(doc_strict.status.code(), Some(1), "{doc_strict:?}");

    assert_eq!(
        std::fs::read(&db_path).expect("read db after doctor"),
        db_bytes,
        "doctor must not mutate future-schema tdln.sqlite"
    );
    assert!(!tmp.path().join("tdln.sqlite-wal").exists());
    assert!(!tmp.path().join("tdln.sqlite-shm").exists());
}

#[test]
fn unsupported_vault_kdf_99_doctor_reports_degraded_health_and_account_ls_exits_5() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let cluster = rt.block_on(tdl_testkit::MockTelegramCluster::start());
    let tmp = tempfile::tempdir().expect("tempdir");
    login_mock_cluster(&cluster, tmp.path(), tmp.path());

    let vault_path = tmp.path().join("vault.enc");
    let mut raw = std::fs::read(&vault_path).expect("read vault.enc");
    assert!(
        raw.len() >= 9 && &raw[0..8] == b"TDLVLT01",
        "valid vault header"
    );
    raw[8] = 99;
    std::fs::write(&vault_path, &raw).expect("write kdf 99 vault.enc");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&vault_path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod 0600 vault.enc");
    }

    // `tdln doctor` (text) exits 0 with degraded health and KDF 99 guidance.
    let doc_text = tdln_with_data(tmp.path(), tmp.path())
        .args(["doctor"])
        .output()
        .expect("run doctor text on kdf 99");
    assert_eq!(doc_text.status.code(), Some(0), "{doc_text:?}");
    let text_out = String::from_utf8(doc_text.stdout).expect("utf8 stdout");
    assert!(text_out.contains("Status: WARN"), "{text_out}");
    assert!(text_out.contains("KDF version 99"), "{text_out}");
    assert!(text_out.contains("tdln recover"), "{text_out}");

    // `tdln doctor --json` exits 0 with healthy=false and store_error naming KDF 99.
    let doc_json = tdln_with_data(tmp.path(), tmp.path())
        .args(["doctor", "--json"])
        .output()
        .expect("run doctor --json on kdf 99");
    assert_eq!(doc_json.status.code(), Some(0), "{doc_json:?}");
    let parsed: serde_json::Value =
        serde_json::from_slice(&doc_json.stdout).expect("valid doctor json");
    assert_eq!(parsed["healthy"], false);
    assert!(
        parsed["secrets"]["store_error"]
            .as_str()
            .is_some_and(|s| s.contains("99") && s.contains("tdln recover")),
        "{parsed}"
    );

    // `tdln doctor --strict` exits 1.
    let doc_strict = tdln_with_data(tmp.path(), tmp.path())
        .args(["doctor", "--strict"])
        .output()
        .expect("run doctor --strict on kdf 99");
    assert_eq!(doc_strict.status.code(), Some(1), "{doc_strict:?}");

    // `tdln account ls` exits 5 with non-corruption version mismatch guidance.
    let acct = tdln_with_data(tmp.path(), tmp.path())
        .args(["account", "ls"])
        .output()
        .expect("run account ls on kdf 99");
    assert_eq!(acct.status.code(), Some(5), "{acct:?}");
    let acct_stderr = String::from_utf8_lossy(&acct.stderr);
    let acct_lower = acct_stderr.to_ascii_lowercase();
    assert!(!acct_lower.contains("corrupted"), "{acct_stderr}");
    assert!(
        !acct_lower.contains("authentication failed"),
        "{acct_stderr}"
    );
    assert!(acct_stderr.contains("99"), "{acct_stderr}");
    assert!(acct_stderr.contains("tdln recover"), "{acct_stderr}");

    assert_eq!(
        std::fs::read(&vault_path).expect("read vault after"),
        raw,
        "vault.enc bytes must remain unchanged"
    );
}

#[test]
fn recover_replace_corrupt_protects_newer_schema_and_short_vault_header() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let cluster = rt.block_on(tdl_testkit::MockTelegramCluster::start());
    let tmp = tempfile::tempdir().expect("tempdir");
    let src_dir = tmp.path().join("src");
    std::fs::create_dir_all(&src_dir).expect("mkdir src");
    login_mock_cluster(&cluster, &src_dir, &src_dir);

    let backup_file = tmp.path().join("valid.backup.tdln");
    let bak = tdln_with_data(&src_dir, &src_dir)
        .args(["backup", "-d"])
        .arg(&backup_file)
        .output()
        .expect("run backup");
    assert_eq!(bak.status.code(), Some(0), "{bak:?}");

    let has_quarantine_dir = |dir: &std::path::Path| -> bool {
        std::fs::read_dir(dir)
            .expect("read dir")
            .filter_map(Result::ok)
            .any(|e| {
                e.path().is_dir()
                    && e.file_name()
                        .to_str()
                        .is_some_and(|n| n.starts_with("corrupt-"))
            })
    };

    // 1. Newer-schema tdln.sqlite (DELETE mode + user_version = LATEST + 1)
    let schema_dir = tmp.path().join("future_schema");
    std::fs::create_dir_all(&schema_dir).expect("mkdir schema_dir");
    let init = tdln_with_data(&schema_dir, &schema_dir)
        .args(["doctor", "--json"])
        .env("TDLN_MTPROTO_ENDPOINT", "127.0.0.1:9")
        .output()
        .expect("init schema_dir");
    assert_eq!(init.status.code(), Some(0), "{init:?}");
    let db_path = schema_dir.join("tdln.sqlite");
    let mut db_bytes = std::fs::read(&db_path).expect("read tdln.sqlite");
    db_bytes[18] = 1;
    db_bytes[19] = 1;
    db_bytes[60..64].copy_from_slice(&(tdl_storage::LATEST_SCHEMA_VERSION + 1).to_be_bytes());
    std::fs::write(&db_path, &db_bytes).expect("write future tdln.sqlite");
    let _ = std::fs::remove_file(schema_dir.join("tdln.sqlite-wal"));
    let _ = std::fs::remove_file(schema_dir.join("tdln.sqlite-shm"));

    let rec_schema = tdln_with_data(&schema_dir, &schema_dir)
        .args(["recover", "--replace-corrupt", "-f"])
        .arg(&backup_file)
        .output()
        .expect("recover against future schema");
    assert_eq!(rec_schema.status.code(), Some(5), "{rec_schema:?}");
    let schema_stderr = String::from_utf8_lossy(&rec_schema.stderr);
    assert!(schema_stderr.contains("Upgrade"), "{schema_stderr}");
    assert!(
        !schema_stderr.contains("--replace-corrupt"),
        "{schema_stderr}"
    );
    assert!(!has_quarantine_dir(&schema_dir));
    assert_eq!(std::fs::read(&db_path).expect("read db after"), db_bytes);
    assert!(!schema_dir.join("tdln.sqlite-wal").exists());
    assert!(!schema_dir.join("tdln.sqlite-shm").exists());

    // 2. Short newer-version vault.enc header (9 bytes: TDLVLT01 + KDF 99)
    let vault_dir = tmp.path().join("future_vault");
    std::fs::create_dir_all(&vault_dir).expect("mkdir vault_dir");
    login_mock_cluster(&cluster, &vault_dir, &vault_dir);
    let vault_path = vault_dir.join("vault.enc");
    let short_v99 = b"TDLVLT01\x63";
    std::fs::write(&vault_path, short_v99).expect("write short kdf 99 vault.enc");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&vault_path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod 0600 vault.enc");
    }

    let rec_vault = tdln_with_data(&vault_dir, &vault_dir)
        .args(["recover", "--replace-corrupt", "-f"])
        .arg(&backup_file)
        .output()
        .expect("recover against short future vault");
    assert_eq!(rec_vault.status.code(), Some(5), "{rec_vault:?}");
    let vault_stderr = String::from_utf8_lossy(&rec_vault.stderr);
    assert!(vault_stderr.contains("99"), "{vault_stderr}");
    assert!(vault_stderr.contains("Upgrade"), "{vault_stderr}");
    assert!(
        !vault_stderr.contains("--replace-corrupt"),
        "{vault_stderr}"
    );
    assert!(!has_quarantine_dir(&vault_dir));
    assert_eq!(
        std::fs::read(&vault_path).expect("read vault after"),
        short_v99
    );
}

mod environment;
