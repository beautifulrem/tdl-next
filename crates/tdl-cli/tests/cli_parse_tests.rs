#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;

use clap::CommandFactory;
use tdl_core::{AppProfile, StorageKind};
use tdl_engine::{ChatExportType, EngineError};
use tdl_protocol::ProxyConfig;
use tdl_tui::{TuiError, TuiExit};

use tdl_cli::cli::{
    ChatCommands, ChatExportArgs, ChatExportTypeArg, Cli, Commands, CompletionShell, GlobalArgs,
    LoginTypeArg,
};
use tdl_cli::commands::chat::parse_export_type;
use tdl_cli::commands::completion::generate_completion_bytes;
use tdl_cli::config::build_app_config_with;
use tdl_cli::exit_code::{CliError, CliExit, tui_exit_to_cli};
use tdl_cli::output::OutputConfig;
use tdl_cli::{has_cli_no_color_flag, parse_cli_from};

#[test]
fn clap_command_tree_passes_debug_assert() {
    Cli::command().debug_assert();
}

#[test]
fn go_command_and_flag_aliases_parse() {
    let dl = parse_cli_from(["tdl", "dl", "-u", "https://t.me/c/2001/11", "--continue"])
        .expect("dl alias");
    assert!(matches!(dl.command, Commands::Download(_)));

    let download =
        parse_cli_from(["tdl", "download", "-f", "exp.json", "--restart"]).expect("download alias");
    assert!(matches!(download.command, Commands::Download(_)));

    let up =
        parse_cli_from(["tdl", "up", "-p", "a.bin", "-c", "me", "--topic", "5"]).expect("up alias");
    assert!(matches!(up.command, Commands::Upload(_)));

    let fwd = parse_cli_from([
        "tdl",
        "fwd",
        "--from",
        "https://t.me/c/1/1",
        "--mode",
        "clone",
    ])
    .expect("fwd alias");
    assert!(matches!(fwd.command, Commands::Forward(_)));

    let upg = parse_cli_from(["tdl", "upgrade", "--dry-run"]).expect("upgrade alias");
    assert!(matches!(upg.command, Commands::Update(_)));

    let ext = parse_cli_from(["tdl", "ext", "ls"]).expect("ext alias");
    assert!(matches!(ext.command, Commands::Extension(_)));

    let exts = parse_cli_from(["tdl", "extensions", "install", "--dry-run", "owner/repo"])
        .expect("extensions alias");
    assert!(matches!(exts.command, Commands::Extension(_)));

    let login_code = parse_cli_from(["tdl", "login", "--code"]).expect("login --code");
    match login_code.command {
        Commands::Login(l) => assert!(l.code_alias),
        other => panic!("unexpected: {other:?}"),
    }

    let login_qr = parse_cli_from(["tdl", "login", "-T", "QR"]).expect("login -T QR");
    match login_qr.command {
        Commands::Login(l) => assert_eq!(l.login_type, Some(LoginTypeArg::Qr)),
        other => panic!("unexpected: {other:?}"),
    }

    let logout_top = parse_cli_from(["tdl", "-n", "work", "logout"]).expect("logout alias");
    assert_eq!(logout_top.global.ns.as_deref(), Some("work"));
    assert!(matches!(logout_top.command, Commands::Logout(_)));
}

#[test]
fn mutually_exclusive_and_missing_required_flags_fail() {
    assert!(parse_cli_from(["tdl", "dl", "-u", "u", "--continue", "--restart"]).is_err());
    assert!(parse_cli_from(["tdl", "dl", "-u", "u", "-i", "mp4", "-e", "jpg"]).is_err());
    assert!(parse_cli_from(["tdl", "up"]).is_err());
    assert!(parse_cli_from(["tdl", "up", "-p", "a.bin", "--chat", "me", "--to", "x"]).is_err());
    assert!(parse_cli_from(["tdl", "up", "-p", "a.bin", "--topic", "5"]).is_err());
    assert!(parse_cli_from(["tdl", "recover"]).is_err());
    assert!(parse_cli_from(["tdl", "dl", "-u", "u", "--json", "--jsonl"]).is_err());
    assert!(parse_cli_from(["tdl", "completion", "invalid_shell"]).is_err());
}

#[test]
fn env_and_cli_precedence_with_api_profile_override() {
    let env_map: HashMap<&str, &str> = HashMap::from([
        ("TDL_NS", "env_ns"),
        ("TDL_STORAGE", "type=bolt,path=/tmp/legacy_bolt"),
        ("TDL_PROXY", "socks5://u:p@127.0.0.1:1080"),
        ("TDL_THREADS", "6"),
        ("TDL_LIMIT", "4"),
        ("TDL_POOL", "12"),
        ("TDL_DELAY", "250ms"),
        ("TDL_RECONNECT_TIMEOUT", "0"),
        ("TDL_SIZE", "262144"),
        ("TDL_TEMPLATE", "{{ .FileName }}"),
        ("TDL_DEBUG", "1"),
        ("TDL_DISABLE_PROGRESS_PS", "true"),
        ("TDL_API_ID", "123456"),
        ("TDL_API_HASH", "custom_hash_abc"),
        ("TDL_MTPROTO_ENDPOINT", "127.0.0.1:19999"),
    ]);

    let globals = GlobalArgs {
        ns: Some("cli_ns".to_string()),
        threads: Some(8),
        ..GlobalArgs::default()
    };

    let app = build_app_config_with(&globals, |k| env_map.get(k).map(|s| (*s).to_string()))
        .expect("build_app_config_with");

    // CLI > env
    assert_eq!(app.namespace.as_str(), "cli_ns");
    assert_eq!(app.threads, 8);
    // Env > defaults
    assert_eq!(app.limit, 4);
    assert_eq!(app.pool_size, 12);
    assert_eq!(app.part_size, 262_144);
    assert_eq!(app.dl_template, "{{ .FileName }}");
    assert_eq!(app.reconnect_timeout, None);
    assert!(app.debug);
    assert!(app.disable_progress_ps);
    assert_eq!(app.storage.kind, StorageKind::Bolt);
    assert!(matches!(app.proxy, ProxyConfig::Socks5 { port: 1080, .. }));
    assert_eq!(
        app.app_profile,
        AppProfile::Custom {
            api_id: 123456,
            api_hash: "custom_hash_abc".to_string()
        }
    );
    assert_eq!(
        app.mtproto_endpoint.map(|a| a.to_string()).as_deref(),
        Some("127.0.0.1:19999")
    );
}

#[test]
fn chat_export_range_validation_rules() {
    let base = ChatExportArgs {
        chat: Some("c".to_string()),
        export_type: ChatExportTypeArg::Time,
        topic: None,
        reply: None,
        input: vec![],
        filter: None,
        output: PathBuf::from("out.json"),
        with_content: false,
        raw: false,
        all: false,
        takeout: false,
    };

    assert!(matches!(
        parse_export_type(&base).expect("empty time"),
        ChatExportType::Time {
            start: None,
            end: None
        }
    ));

    let two_id = ChatExportArgs {
        export_type: ChatExportTypeArg::Id,
        input: vec![10, 20],
        ..base.clone()
    };
    assert!(matches!(
        parse_export_type(&two_id).expect("two id"),
        ChatExportType::Id {
            min_id: Some(10),
            max_id: Some(20)
        }
    ));

    let one_id = ChatExportArgs {
        export_type: ChatExportTypeArg::Id,
        input: vec![10],
        ..base.clone()
    };
    assert!(parse_export_type(&one_id).is_err());

    let three_id = ChatExportArgs {
        export_type: ChatExportTypeArg::Id,
        input: vec![1, 2, 3],
        ..base.clone()
    };
    assert!(parse_export_type(&three_id).is_err());

    let last_one = ChatExportArgs {
        export_type: ChatExportTypeArg::Last,
        input: vec![5],
        ..base.clone()
    };
    assert!(matches!(
        parse_export_type(&last_one).expect("last 5"),
        ChatExportType::Last { count: 5 }
    ));

    let last_two = ChatExportArgs {
        export_type: ChatExportTypeArg::Last,
        input: vec![1, 2],
        ..base
    };
    assert!(parse_export_type(&last_two).is_err());
}

#[test]
fn no_color_overrides_force_color_and_term_dumb_disables_color() {
    let env_nocolor = HashMap::from([
        ("NO_COLOR", "1"),
        ("CLICOLOR_FORCE", "1"),
        ("FORCE_COLOR", "1"),
        ("TERM", "xterm-256color"),
    ]);
    let cfg = OutputConfig::detect_with(false, false, false, true, true, |k| {
        env_nocolor.get(k).map(|s| (*s).to_string())
    });
    assert!(cfg.no_color);
    assert!(!cfg.color_stderr());
    assert!(!cfg.color_stdout());

    let env_dumb = HashMap::from([("TERM", "dumb")]);
    let cfg_dumb = OutputConfig::detect_with(false, false, false, true, true, |k| {
        env_dumb.get(k).map(|s| (*s).to_string())
    });
    assert!(cfg_dumb.term_dumb);
    assert!(!cfg_dumb.color_stderr());
}

#[test]
fn deterministic_exit_code_mappings() {
    assert_eq!(CliError::BrokenPipe.exit_code(None), CliExit::Ok);
    assert_eq!(
        CliError::Usage("bad".into()).exit_code(None),
        CliExit::Usage
    );
    assert_eq!(
        CliError::Tui(TuiError::NotATty).exit_code(None),
        CliExit::Usage
    );
    assert_eq!(
        CliError::Engine(EngineError::AuthError("no auth".into())).exit_code(None),
        CliExit::Auth
    );
    assert_eq!(
        CliError::Engine(EngineError::Protocol("conn refused".into())).exit_code(None),
        CliExit::Network
    );
    assert_eq!(
        CliError::Engine(EngineError::UnsafePath("traversal".into())).exit_code(None),
        CliExit::Storage
    );
    assert_eq!(
        CliError::Engine(EngineError::Integrity("sha mismatch".into())).exit_code(None),
        CliExit::Integrity
    );
    assert_eq!(
        CliError::Engine(EngineError::Canceled).exit_code(Some(2)),
        CliExit::SigInt
    );
    assert_eq!(
        tui_exit_to_cli(TuiExit::Interrupted { signal: 15 }),
        CliExit::SigTerm
    );
}

#[test]
fn shell_completions_contain_expected_markers() {
    let bash = String::from_utf8(generate_completion_bytes(CompletionShell::Bash)).expect("utf8");
    assert!(bash.contains("complete") && bash.contains("_tdl"));

    let zsh = String::from_utf8(generate_completion_bytes(CompletionShell::Zsh)).expect("utf8");
    assert!(zsh.contains("#compdef") || zsh.contains("compdef"));

    let fish = String::from_utf8(generate_completion_bytes(CompletionShell::Fish)).expect("utf8");
    assert!(fish.contains("complete -c tdl"));

    let ps =
        String::from_utf8(generate_completion_bytes(CompletionShell::Powershell)).expect("utf8");
    assert!(ps.contains("Register-ArgumentCompleter"));

    let elvish =
        String::from_utf8(generate_completion_bytes(CompletionShell::Elvish)).expect("utf8");
    assert!(elvish.contains("tdl"));
}

#[test]
fn debug_and_disable_progress_ps_flags_parse_with_boolish_values() {
    let dbg_before = parse_cli_from(["tdl", "--debug", "version"]).expect("--debug version");
    assert!(dbg_before.global.debug);
    assert!(matches!(dbg_before.command, Commands::Version));

    let dbg_after = parse_cli_from(["tdl", "version", "--debug"]).expect("version --debug");
    assert!(dbg_after.global.debug);

    let ps_before = parse_cli_from(["tdl", "--disable-progress-ps", "version"])
        .expect("--disable-progress-ps version");
    assert!(ps_before.global.disable_progress_ps);
    assert!(matches!(ps_before.command, Commands::Version));

    let ps_after = parse_cli_from(["tdl", "version", "--disable-progress-ps"])
        .expect("version --disable-progress-ps");
    assert!(ps_after.global.disable_progress_ps);

    // ArgAction::SetTrue takes no positional CLI argument
    let no_pos = parse_cli_from(["tdl", "--debug", "doctor"]).expect("--debug doctor");
    assert!(no_pos.global.debug);
    assert!(matches!(no_pos.command, Commands::Doctor(_)));
}

#[test]
fn partial_or_malformed_api_id_and_hash_return_usage_error() {
    let globals = GlobalArgs::default();

    for bad_env in [
        HashMap::from([("TDL_API_ID", "not_an_int")]),
        HashMap::from([("TDL_API_ID", "12345")]),
        HashMap::from([("TDL_API_ID", "12345"), ("TDL_API_HASH", "   ")]),
        HashMap::from([("TDL_API_HASH", "custom_hash_only")]),
        HashMap::from([("TDL_API_ID", "0"), ("TDL_API_HASH", "custom_hash")]),
        HashMap::from([("TDL_API_ID", "-5"), ("TDL_API_HASH", "custom_hash")]),
    ] {
        let err = build_app_config_with(&globals, |k| bad_env.get(k).map(|s| (*s).to_string()))
            .expect_err("partial or malformed TDL_API_ID/HASH must fail");
        assert_eq!(
            err.exit_code(None),
            CliExit::Usage,
            "unexpected exit for {err:?}"
        );
    }

    let blank_env = HashMap::from([("TDL_API_ID", "   "), ("TDL_API_HASH", "   ")]);
    let app = build_app_config_with(&globals, |k| blank_env.get(k).map(|s| (*s).to_string()))
        .expect("whitespace-only API env should fall back to builtin");
    assert!(matches!(app.app_profile, AppProfile::Builtin { .. }));
}

#[test]
fn explicit_empty_or_whitespace_namespace_flag_returns_usage_error() {
    for bad_ns in ["", "   ", "\t\n"] {
        let globals = GlobalArgs {
            ns: Some(bad_ns.to_string()),
            ..GlobalArgs::default()
        };
        let err = build_app_config_with(&globals, |_| None)
            .expect_err("explicit empty/whitespace -n namespace must fail");
        assert_eq!(
            err.exit_code(None),
            CliExit::Usage,
            "unexpected exit for ns={bad_ns:?}: {err:?}"
        );
    }

    let tdl_bin = env!("CARGO_BIN_EXE_tdl");
    let tmp = tempfile::tempdir().expect("tempdir");
    for bad_ns in ["", "   "] {
        let out = Command::new(tdl_bin)
            .args(["-n", bad_ns, "account", "ls"])
            .env("HOME", tmp.path())
            .env("TDL_DATA_DIR", tmp.path())
            .env("TDL_DISABLE_KEYRING", "1")
            .output()
            .expect("run tdl -n '' account ls");
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for -n {bad_ns:?}, got {:?}",
            out.status.code()
        );
    }
}

#[test]
fn has_cli_no_color_flag_respects_double_dash_separator() {
    let to_os = |items: &[&str]| -> Vec<OsString> { items.iter().map(OsString::from).collect() };
    assert!(has_cli_no_color_flag(&to_os(&[
        "tdl",
        "--no-color",
        "--help"
    ])));
    assert!(has_cli_no_color_flag(&to_os(&[
        "tdl",
        "--help",
        "--no-color"
    ])));
    assert!(!has_cli_no_color_flag(&to_os(&["tdl", "--", "--no-color"])));
    assert!(!has_cli_no_color_flag(&to_os(&["tdl", "--help"])));
}

#[test]
fn binary_honors_boolish_envs_jsonl_single_line_and_api_id_validation() {
    let tdl_bin = env!("CARGO_BIN_EXE_tdl");
    let tmp = tempfile::tempdir().expect("tempdir");

    for (key, val) in [
        ("TDL_DEBUG", "1"),
        ("TDL_DEBUG", "0"),
        ("TDL_DISABLE_PROGRESS_PS", "1"),
        ("TDL_DISABLE_PROGRESS_PS", "0"),
    ] {
        let out = Command::new(tdl_bin)
            .arg("version")
            .env("HOME", tmp.path())
            .env("TDL_DISABLE_KEYRING", "1")
            .env_remove("TDL_DEBUG")
            .env_remove("TDL_DISABLE_PROGRESS_PS")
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

    for key in ["TDL_DEBUG", "TDL_DISABLE_PROGRESS_PS"] {
        let bad = Command::new(tdl_bin)
            .arg("version")
            .env("HOME", tmp.path())
            .env_remove("TDL_DEBUG")
            .env_remove("TDL_DISABLE_PROGRESS_PS")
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
        let out = Command::new(tdl_bin)
            .args(&args)
            .env("HOME", tmp.path())
            .env("TDL_DATA_DIR", tmp.path())
            .env("TDL_DISABLE_KEYRING", "1")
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

    // Partial / malformed TDL_API_ID / TDL_API_HASH must exit 2
    for envs in [
        vec![("TDL_API_ID", "not_an_int")],
        vec![("TDL_API_ID", "12345")],
        vec![("TDL_API_HASH", "custom_hash_only")],
    ] {
        let mut cmd = Command::new(tdl_bin);
        cmd.args(["doctor", "--json"])
            .env("HOME", tmp.path())
            .env("TDL_DATA_DIR", tmp.path())
            .env("TDL_DISABLE_KEYRING", "1")
            .env_remove("TDL_API_ID")
            .env_remove("TDL_API_HASH");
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
fn negative_peer_ids_parse_without_swallowing_flags() {
    let up_chat =
        parse_cli_from(["tdl", "up", "-p", "a.bin", "-c", "-1000000002001"]).expect("up -c");
    match up_chat.command {
        Commands::Upload(u) => assert_eq!(u.chat.as_deref(), Some("-1000000002001")),
        other => panic!("unexpected command: {other:?}"),
    }

    let up_to =
        parse_cli_from(["tdl", "up", "-p", "a.bin", "--to", "-1000000002001"]).expect("up --to");
    match up_to.command {
        Commands::Upload(u) => assert_eq!(u.to.as_deref(), Some("-1000000002001")),
        other => panic!("unexpected command: {other:?}"),
    }

    let fwd_to = parse_cli_from([
        "tdl",
        "forward",
        "--from",
        "https://t.me/c/2001/11",
        "--to",
        "-1000000002001",
    ])
    .expect("forward --to");
    match fwd_to.command {
        Commands::Forward(f) => assert_eq!(f.to.as_deref(), Some("-1000000002001")),
        other => panic!("unexpected command: {other:?}"),
    }

    let chat_export =
        parse_cli_from(["tdl", "chat", "export", "-c", "-1000000002001"]).expect("chat export -c");
    match chat_export.command {
        Commands::Chat(c) => match c.command {
            ChatCommands::Export(e) => assert_eq!(e.chat.as_deref(), Some("-1000000002001")),
            other => panic!("unexpected chat command: {other:?}"),
        },
        other => panic!("unexpected command: {other:?}"),
    }

    let chat_users =
        parse_cli_from(["tdl", "chat", "users", "-c", "-3001"]).expect("chat users -c");
    match chat_users.command {
        Commands::Chat(c) => match c.command {
            ChatCommands::Users(u) => assert_eq!(u.chat.as_deref(), Some("-3001")),
            other => panic!("unexpected chat command: {other:?}"),
        },
        other => panic!("unexpected command: {other:?}"),
    }

    // `allow_negative_numbers = true` must NOT swallow subsequent long/short flags.
    assert!(
        parse_cli_from([
            "tdl",
            "forward",
            "--from",
            "https://t.me/c/2001/11",
            "--to",
            "--dry-run",
        ])
        .is_err()
    );
    assert!(parse_cli_from(["tdl", "up", "-p", "a.bin", "-c", "--photo"]).is_err());
    assert!(parse_cli_from(["tdl", "up", "-p", "a.bin", "--to", "--photo"]).is_err());
    assert!(parse_cli_from(["tdl", "chat", "export", "-c", "--raw"]).is_err());
    assert!(parse_cli_from(["tdl", "chat", "users", "-c", "--raw"]).is_err());
}
