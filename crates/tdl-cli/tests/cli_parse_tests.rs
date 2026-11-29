#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;

use clap::CommandFactory;
use tdl_core::{AppProfile, StorageKind};
use tdl_engine::{ChatExportType, EngineError};
use tdl_protocol::ProxyConfig;
#[cfg(feature = "tui")]
use tdl_tui::{TuiError, TuiExit};

use tdl_cli::cli::{
    ChatCommands, ChatExportArgs, ChatExportTypeArg, Cli, Commands, CompletionShell, GlobalArgs,
    LoginTypeArg,
};
use tdl_cli::commands::chat::parse_export_type;
use tdl_cli::commands::completion::generate_completion_bytes;
use tdl_cli::config::build_app_config_with;
#[cfg(feature = "tui")]
use tdl_cli::exit_code::tui_exit_to_cli;
use tdl_cli::exit_code::{CliError, CliExit};
use tdl_cli::output::OutputConfig;
use tdl_cli::{has_cli_no_color_flag, parse_cli_from};

#[test]
fn clap_command_tree_passes_debug_assert() {
    Cli::command().debug_assert();
}

#[test]
fn go_command_and_flag_aliases_parse() {
    let dl = parse_cli_from(["tdln", "dl", "-u", "https://t.me/c/2001/11", "--continue"])
        .expect("dl alias");
    assert!(matches!(dl.command, Commands::Download(_)));

    let download = parse_cli_from(["tdln", "download", "-f", "exp.json", "--restart"])
        .expect("download alias");
    assert!(matches!(download.command, Commands::Download(_)));

    let up = parse_cli_from(["tdln", "up", "-p", "a.bin", "-c", "me", "--topic", "5"])
        .expect("up alias");
    assert!(matches!(up.command, Commands::Upload(_)));

    let fwd = parse_cli_from([
        "tdln",
        "fwd",
        "--from",
        "https://t.me/c/1/1",
        "--mode",
        "clone",
    ])
    .expect("fwd alias");
    assert!(matches!(fwd.command, Commands::Forward(_)));

    let upg = parse_cli_from(["tdln", "upgrade", "--dry-run"]).expect("upgrade alias");
    assert!(matches!(upg.command, Commands::Update(_)));

    let ext = parse_cli_from(["tdln", "ext", "ls"]).expect("ext alias");
    assert!(matches!(ext.command, Commands::Extension(_)));

    let exts = parse_cli_from(["tdln", "extensions", "install", "--dry-run", "owner/repo"])
        .expect("extensions alias");
    assert!(matches!(exts.command, Commands::Extension(_)));

    let login_code = parse_cli_from(["tdln", "login", "--code"]).expect("login --code");
    match login_code.command {
        Commands::Login(l) => assert!(l.code_alias),
        other => panic!("unexpected: {other:?}"),
    }

    let login_qr = parse_cli_from(["tdln", "login", "-T", "QR"]).expect("login -T QR");
    match login_qr.command {
        Commands::Login(l) => assert_eq!(l.login_type, Some(LoginTypeArg::Qr)),
        other => panic!("unexpected: {other:?}"),
    }

    let logout_top = parse_cli_from(["tdln", "-n", "work", "logout"]).expect("logout alias");
    assert_eq!(logout_top.global.ns.as_deref(), Some("work"));
    assert!(matches!(logout_top.command, Commands::Logout(_)));
}

#[test]
fn mutually_exclusive_and_missing_required_flags_fail() {
    assert!(parse_cli_from(["tdln", "dl", "-u", "u", "--continue", "--restart"]).is_err());
    assert!(parse_cli_from(["tdln", "dl", "-u", "u", "-i", "mp4", "-e", "jpg"]).is_err());
    assert!(parse_cli_from(["tdln", "up"]).is_err());
    assert!(parse_cli_from(["tdln", "up", "-p", "a.bin", "--to", "x"]).is_err());
    assert!(parse_cli_from(["tdln", "up", "-p", "a.bin", "--topic", "5"]).is_err());
    assert!(parse_cli_from(["tdln", "dl", "-u", "u", "--filter", "x"]).is_err());
    assert!(parse_cli_from(["tdln", "chat", "ls", "--filter", "x"]).is_err());
    assert!(parse_cli_from(["tdln", "chat", "export", "--filter", "x"]).is_err());
    let fwd_topic = parse_cli_from([
        "tdln",
        "forward",
        "--from",
        "https://t.me/c/1/1",
        "--to",
        "me",
        "--topic",
        "5",
    ])
    .expect("forward --topic");
    match fwd_topic.command {
        Commands::Forward(f) => {
            assert_eq!(f.to.as_deref(), Some("me"));
            assert_eq!(f.topic, Some(5));
        }
        other => panic!("unexpected command: {other:?}"),
    }
    assert!(parse_cli_from(["tdln", "recover"]).is_err());
    assert!(Cli::command().find_subcommand("migrate").is_none());
    let migrate_parsed = parse_cli_from(["tdln", "migrate"]).expect("external fallback");
    assert!(matches!(migrate_parsed.command, Commands::External(_)));
    assert!(parse_cli_from(["tdln", "dl", "-u", "u", "--json", "--jsonl"]).is_err());
    assert!(parse_cli_from(["tdln", "completion", "invalid_shell"]).is_err());
}

#[test]
fn env_and_cli_precedence_with_api_profile_override() {
    let env_map: HashMap<&str, &str> = HashMap::from([
        ("TDLN_NS", "env_ns"),
        ("TDLN_STORAGE", "type=sqlite,path=/tmp/tdln.sqlite"),
        ("TDLN_PROXY", "socks5://u:p@127.0.0.1:1080"),
        ("TDLN_THREADS", "6"),
        ("TDLN_LIMIT", "4"),
        ("TDLN_POOL", "12"),
        ("TDLN_DELAY", "250ms"),
        ("TDLN_RECONNECT_TIMEOUT", "0"),
        ("TDLN_SIZE", "262144"),
        ("TDLN_TEMPLATE", "{{ .FileName }}"),
        ("TDLN_DEBUG", "1"),
        ("TDLN_DISABLE_PROGRESS_PS", "true"),
        ("TDLN_API_ID", "123456"),
        ("TDLN_API_HASH", "custom_hash_abc"),
        ("TDLN_MTPROTO_ENDPOINT", "127.0.0.1:19999"),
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
    assert_eq!(app.storage.kind, StorageKind::Sqlite);
    assert_eq!(app.storage.path, Some(PathBuf::from("/tmp/tdln.sqlite")));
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
    #[cfg(feature = "tui")]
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
    #[cfg(feature = "tui")]
    assert_eq!(
        tui_exit_to_cli(TuiExit::Interrupted { signal: 15 }),
        CliExit::SigTerm
    );
}

#[test]
fn shell_completions_contain_expected_markers() {
    let bash = String::from_utf8(generate_completion_bytes(CompletionShell::Bash)).expect("utf8");
    assert!(bash.contains("complete") && bash.contains("_tdln"));

    let zsh = String::from_utf8(generate_completion_bytes(CompletionShell::Zsh)).expect("utf8");
    assert!(zsh.contains("#compdef") || zsh.contains("compdef"));

    let fish = String::from_utf8(generate_completion_bytes(CompletionShell::Fish)).expect("utf8");
    assert!(fish.contains("complete -c tdln"));

    let ps =
        String::from_utf8(generate_completion_bytes(CompletionShell::Powershell)).expect("utf8");
    assert!(ps.contains("Register-ArgumentCompleter"));

    let elvish =
        String::from_utf8(generate_completion_bytes(CompletionShell::Elvish)).expect("utf8");
    assert!(elvish.contains("tdln"));
}

#[test]
fn debug_and_disable_progress_ps_flags_parse_with_boolish_values() {
    let dbg_before = parse_cli_from(["tdln", "--debug", "version"]).expect("--debug version");
    assert!(dbg_before.global.debug);
    assert!(matches!(dbg_before.command, Commands::Version));

    let dbg_after = parse_cli_from(["tdln", "version", "--debug"]).expect("version --debug");
    assert!(dbg_after.global.debug);

    let ps_before = parse_cli_from(["tdln", "--disable-progress-ps", "version"])
        .expect("--disable-progress-ps version");
    assert!(ps_before.global.disable_progress_ps);
    assert!(matches!(ps_before.command, Commands::Version));

    let ps_after = parse_cli_from(["tdln", "version", "--disable-progress-ps"])
        .expect("version --disable-progress-ps");
    assert!(ps_after.global.disable_progress_ps);

    // ArgAction::SetTrue takes no positional CLI argument
    let no_pos = parse_cli_from(["tdln", "--debug", "doctor"]).expect("--debug doctor");
    assert!(no_pos.global.debug);
    assert!(matches!(no_pos.command, Commands::Doctor(_)));
}

#[test]
fn partial_or_malformed_api_id_and_hash_return_usage_error() {
    let globals = GlobalArgs::default();

    for bad_env in [
        HashMap::from([("TDLN_API_ID", "not_an_int")]),
        HashMap::from([("TDLN_API_ID", "12345")]),
        HashMap::from([("TDLN_API_ID", "12345"), ("TDLN_API_HASH", "   ")]),
        HashMap::from([("TDLN_API_HASH", "custom_hash_only")]),
        HashMap::from([("TDLN_API_ID", "0"), ("TDLN_API_HASH", "custom_hash")]),
        HashMap::from([("TDLN_API_ID", "-5"), ("TDLN_API_HASH", "custom_hash")]),
    ] {
        let err = build_app_config_with(&globals, |k| bad_env.get(k).map(|s| (*s).to_string()))
            .expect_err("partial or malformed TDLN_API_ID/HASH must fail");
        assert_eq!(
            err.exit_code(None),
            CliExit::Usage,
            "unexpected exit for {err:?}"
        );
    }

    let blank_env = HashMap::from([("TDLN_API_ID", "   "), ("TDLN_API_HASH", "   ")]);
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

    let tdl_bin = env!("CARGO_BIN_EXE_tdln");
    let tmp = tempfile::tempdir().expect("tempdir");
    for bad_ns in ["", "   "] {
        let out = Command::new(tdl_bin)
            .args(["-n", bad_ns, "account", "ls"])
            .env("HOME", tmp.path())
            .env("TDLN_DATA_DIR", tmp.path())
            .env("TDLN_DISABLE_KEYRING", "1")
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
        "tdln",
        "--no-color",
        "--help"
    ])));
    assert!(has_cli_no_color_flag(&to_os(&[
        "tdln",
        "--help",
        "--no-color"
    ])));
    assert!(!has_cli_no_color_flag(&to_os(&[
        "tdln",
        "--",
        "--no-color"
    ])));
    assert!(!has_cli_no_color_flag(&to_os(&["tdln", "--help"])));
}

#[test]
fn binary_honors_boolish_envs_jsonl_single_line_and_api_id_validation() {
    let tdl_bin = env!("CARGO_BIN_EXE_tdln");
    let tmp = tempfile::tempdir().expect("tempdir");

    for (key, val) in [
        ("TDLN_DEBUG", "1"),
        ("TDLN_DEBUG", "0"),
        ("TDLN_DISABLE_PROGRESS_PS", "1"),
        ("TDLN_DISABLE_PROGRESS_PS", "0"),
    ] {
        let out = Command::new(tdl_bin)
            .arg("version")
            .env("HOME", tmp.path())
            .env("TDLN_DISABLE_KEYRING", "1")
            .env_remove("TDLN_DEBUG")
            .env_remove("TDLN_DISABLE_PROGRESS_PS")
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
        let bad = Command::new(tdl_bin)
            .arg("version")
            .env("HOME", tmp.path())
            .env_remove("TDLN_DEBUG")
            .env_remove("TDLN_DISABLE_PROGRESS_PS")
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
            .env("TDLN_DATA_DIR", tmp.path())
            .env("TDLN_DISABLE_KEYRING", "1")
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
        let mut cmd = Command::new(tdl_bin);
        cmd.args(["doctor", "--json"])
            .env("HOME", tmp.path())
            .env("TDLN_DATA_DIR", tmp.path())
            .env("TDLN_DISABLE_KEYRING", "1")
            .env_remove("TDLN_API_ID")
            .env_remove("TDLN_API_HASH");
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
        parse_cli_from(["tdln", "up", "-p", "a.bin", "-c", "-1000000002001"]).expect("up -c");
    match up_chat.command {
        Commands::Upload(u) => assert_eq!(u.chat.as_deref(), Some("-1000000002001")),
        other => panic!("unexpected command: {other:?}"),
    }

    let fwd_to = parse_cli_from([
        "tdln",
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
        parse_cli_from(["tdln", "chat", "export", "-c", "-1000000002001"]).expect("chat export -c");
    match chat_export.command {
        Commands::Chat(c) => match c.command {
            ChatCommands::Export(e) => assert_eq!(e.chat.as_deref(), Some("-1000000002001")),
            other => panic!("unexpected chat command: {other:?}"),
        },
        other => panic!("unexpected command: {other:?}"),
    }

    let chat_users =
        parse_cli_from(["tdln", "chat", "users", "-c", "-3001"]).expect("chat users -c");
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
            "tdln",
            "forward",
            "--from",
            "https://t.me/c/2001/11",
            "--to",
            "--dry-run",
        ])
        .is_err()
    );
    assert!(parse_cli_from(["tdln", "up", "-p", "a.bin", "-c", "--photo"]).is_err());
    assert!(parse_cli_from(["tdln", "chat", "export", "-c", "--raw"]).is_err());
    assert!(parse_cli_from(["tdln", "chat", "users", "-c", "--raw"]).is_err());
}

#[test]
fn legacy_storage_specs_and_removed_migrate_command_are_rejected() {
    let globals = GlobalArgs::default();
    for bad_spec in [
        "bolt",
        "bbolt",
        "file",
        "type=bolt,path=/tmp/legacy_bolt",
        "type=file,path=/tmp/legacy_file.json",
    ] {
        let env_map: HashMap<&str, &str> = HashMap::from([("TDLN_STORAGE", bad_spec)]);
        let err = build_app_config_with(&globals, |k| env_map.get(k).map(|s| (*s).to_string()))
            .expect_err("legacy storage spec must fail");
        assert_eq!(
            err.exit_code(None),
            CliExit::Usage,
            "expected CliExit::Usage for TDLN_STORAGE={bad_spec}"
        );
    }

    let tdl_bin = env!("CARGO_BIN_EXE_tdln");
    let tmp = tempfile::tempdir().expect("tempdir");
    let migrate_out = Command::new(tdl_bin)
        .arg("migrate")
        .env("HOME", tmp.path())
        .env("TDLN_DATA_DIR", tmp.path())
        .env("TDLN_DISABLE_KEYRING", "1")
        .output()
        .expect("run tdl migrate");
    assert!(
        !migrate_out.status.success(),
        "removed `tdl migrate` command must fail"
    );
}

#[test]
fn optional_tui_and_serve_feature_gates_match_compiled_cli() {
    #[cfg(feature = "tui")]
    {
        assert!(Cli::command().find_subcommand("tui").is_some());
        let parsed = parse_cli_from(["tdln", "tui"]).expect("tui subcommand enabled");
        assert!(matches!(parsed.command, Commands::Tui(_)));
    }
    #[cfg(not(feature = "tui"))]
    {
        assert!(Cli::command().find_subcommand("tui").is_none());
        let parsed =
            parse_cli_from(["tdln", "tui"]).expect("external fallback without tui feature");
        assert!(matches!(parsed.command, Commands::External(_)));
    }

    #[cfg(feature = "serve")]
    {
        let parsed = parse_cli_from(["tdln", "dl", "-u", "u", "--serve", "--port", "9090"])
            .expect("dl --serve enabled");
        match parsed.command {
            Commands::Download(dl) => {
                assert!(dl.serve);
                assert_eq!(dl.port, 9090);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
    #[cfg(not(feature = "serve"))]
    {
        assert!(parse_cli_from(["tdln", "dl", "-u", "u", "--serve"]).is_err());
        assert!(parse_cli_from(["tdln", "dl", "-u", "u", "--port", "9090"]).is_err());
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
    let tdl_bin = env!("CARGO_BIN_EXE_tdln");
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
        let out = Command::new(tdl_bin)
            .args(&cli_args)
            .env("HOME", tmp.path())
            .env("TDLN_DATA_DIR", tmp.path())
            .env("TDLN_DISABLE_KEYRING", "1")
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
    let tdl_bin = env!("CARGO_BIN_EXE_tdln");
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
        let out = Command::new(tdl_bin)
            .args(&args)
            .env("HOME", tmp.path())
            .env("TDLN_DATA_DIR", tmp.path())
            .env("TDLN_DISABLE_KEYRING", "1")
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

    let tdl_bin = env!("CARGO_BIN_EXE_tdln");
    let tmp = tempfile::tempdir().expect("tempdir");
    let untouched_data_dir = tmp.path().join("untouched_state");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
    let closed_port = listener.local_addr().expect("addr").port();
    drop(listener);

    let _out = Command::new(tdl_bin)
        .args(["update", "--dry-run"])
        .env("HOME", tmp.path())
        .env("TDLN_DATA_DIR", &untouched_data_dir)
        .env("TDLN_DISABLE_KEYRING", "1")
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
