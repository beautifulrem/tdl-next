use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use clap::{CommandFactory, Parser};
use tdl_core::{AppProfile, StorageKind};
use tdl_engine::{ChatExportType, EngineError};
use tdl_protocol::ProxyConfig;
#[cfg(feature = "tui")]
use tdl_tui::{TuiError, TuiExit};

use tdl_cli::cli::{
    ChatCommands, ChatExportArgs, ChatExportTypeArg, Cli, Commands, CompletionShell, GlobalArgs,
    LoginTypeArg,
};
#[cfg(feature = "tui")]
use tdl_cli::tui_exit_to_cli;
use tdl_cli::{
    CliError, CliExit, OutputConfig, build_app_config_with, generate_completion_bytes,
    has_cli_no_color_flag, parse_export_type,
};

use crate::common::tdln_with_data;

#[test]
fn negative_numeric_values_parse_through_to_validators() {
    // Before allow_negative_numbers, `--threads -5` failed at the clap level with
    // "unexpected argument '-5'". Now `-5` is treated as the value: usize args reject
    // it with a clear invalid-value error naming the flag, while signed/string args
    // parse through to their validators.
    let err = Cli::try_parse_from(["tdln", "dl", "-u", "https://t.me/c/1/1", "--threads", "-5"])
        .expect_err("usize rejects negative");
    let msg = err.to_string();
    assert!(
        msg.contains("--threads") && msg.contains("-5") && !msg.contains("unexpected argument"),
        "error must name the flag and value, got: {msg}"
    );
    assert!(
        msg.contains("expected a non-negative integer"),
        "error must use the clear count wording, got: {msg}"
    );

    // Same clear wording across the other unsigned count flags.
    for args in [
        vec!["tdln", "dl", "-u", "https://t.me/c/1/1", "--limit", "-2"],
        vec!["tdln", "dl", "-u", "https://t.me/c/1/1", "--pool", "-3"],
        vec![
            "tdln",
            "dl",
            "-u",
            "https://t.me/c/1/1",
            "--max-size",
            "-100",
        ],
        vec![
            "tdln",
            "dl",
            "-u",
            "https://t.me/c/1/1",
            "--min-size",
            "abc",
        ],
    ] {
        let err = Cli::try_parse_from(args.clone()).expect_err("must reject");
        let msg = err.to_string();
        assert!(
            msg.contains("expected a non-negative integer") && !msg.contains("unexpected argument"),
            "args {args:?} produced: {msg}"
        );
    }

    let cli = Cli::try_parse_from(["tdln", "dl", "-u", "https://t.me/c/1/1", "--delay", "-5"])
        .expect("delay parses as string");
    let err = build_app_config_with(&cli.global, |_| None)
        .expect_err("negative delay must be rejected by validator");
    assert!(
        err.to_string().contains("-5") && err.to_string().contains("negative"),
        "validator message must quote the bad value, got: {err}"
    );

    let cli = Cli::try_parse_from(["tdln", "dl", "-u", "https://t.me/c/1/1", "--size", "-5"])
        .expect("size is i32 and parses");
    let err = build_app_config_with(&cli.global, |_| None)
        .expect_err("negative size must be rejected by validator");
    assert!(
        err.to_string().contains("size") || err.to_string().contains("chunk"),
        "validator message must mention size/chunk, got: {err}"
    );
}

#[test]
fn clap_command_tree_passes_debug_assert() {
    Cli::command().debug_assert();
}

#[test]
fn go_command_and_flag_aliases_parse() {
    let dl = Cli::try_parse_from(["tdln", "dl", "-u", "https://t.me/c/2001/11", "--continue"])
        .expect("dl alias");
    assert!(matches!(dl.command, Commands::Download(_)));

    let download = Cli::try_parse_from(["tdln", "download", "-f", "exp.json", "--restart"])
        .expect("download alias");
    assert!(matches!(download.command, Commands::Download(_)));

    let up = Cli::try_parse_from(["tdln", "up", "-p", "a.bin", "-c", "me", "--topic", "5"])
        .expect("up alias");
    assert!(matches!(up.command, Commands::Upload(_)));

    let fwd = Cli::try_parse_from([
        "tdln",
        "fwd",
        "--from",
        "https://t.me/c/1/1",
        "--mode",
        "clone",
    ])
    .expect("fwd alias");
    assert!(matches!(fwd.command, Commands::Forward(_)));

    let upg = Cli::try_parse_from(["tdln", "upgrade", "--dry-run"]).expect("upgrade alias");
    assert!(matches!(upg.command, Commands::Update(_)));

    let ext = Cli::try_parse_from(["tdln", "ext", "ls"]).expect("ext alias");
    assert!(matches!(ext.command, Commands::Extension(_)));

    let exts = Cli::try_parse_from(["tdln", "extensions", "install", "--dry-run", "owner/repo"])
        .expect("extensions alias");
    assert!(matches!(exts.command, Commands::Extension(_)));

    let login_code = Cli::try_parse_from(["tdln", "login", "--code"]).expect("login --code");
    match login_code.command {
        Commands::Login(l) => assert!(l.code_alias),
        other => panic!("unexpected: {other:?}"),
    }

    let login_qr = Cli::try_parse_from(["tdln", "login", "-T", "QR"]).expect("login -T QR");
    match login_qr.command {
        Commands::Login(l) => assert_eq!(l.login_type, Some(LoginTypeArg::Qr)),
        other => panic!("unexpected: {other:?}"),
    }

    let logout_top = Cli::try_parse_from(["tdln", "-n", "work", "logout"]).expect("logout alias");
    assert_eq!(logout_top.global.ns.as_deref(), Some("work"));
    assert!(matches!(logout_top.command, Commands::Logout(_)));
}

#[test]
fn mutually_exclusive_and_missing_required_flags_fail() {
    assert!(Cli::try_parse_from(["tdln", "dl", "-u", "u", "--continue", "--restart"]).is_err());
    assert!(Cli::try_parse_from(["tdln", "dl", "-u", "u", "-i", "mp4", "-e", "jpg"]).is_err());
    assert!(Cli::try_parse_from(["tdln", "dl", "-c", "me", "-u", "u"]).is_err());
    assert!(Cli::try_parse_from(["tdln", "dl", "-c", "me", "-f", "out.json"]).is_err());
    for bad in [
        &["tdln", "dl", "-u", "u", "--topic", "100"][..],
        &["tdln", "dl", "-f", "out.json", "--topic", "100"],
        &["tdln", "dl", "-u", "u", "--incremental"],
        &["tdln", "dl", "-f", "out.json", "--incremental"],
        &["tdln", "dl", "-u", "u", "--watch", "60"],
        &["tdln", "dl", "-f", "out.json", "--watch", "60"],
    ] {
        assert_eq!(
            Cli::try_parse_from(bad)
                .expect_err("source conflict")
                .kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "{bad:?}"
        );
    }
    assert!(Cli::try_parse_from(["tdln", "dl", "-c", "me", "--topic", "100"]).is_ok());
    assert!(
        Cli::try_parse_from(["tdln", "dl", "-c", "me", "--incremental", "--watch", "60"]).is_ok()
    );
    assert!(Cli::try_parse_from(["tdln", "up"]).is_err());
    assert!(Cli::try_parse_from(["tdln", "up", "-p", "a.bin", "--to", "x"]).is_err());
    assert!(Cli::try_parse_from(["tdln", "up", "-p", "a.bin", "--topic", "5"]).is_err());
    assert!(Cli::try_parse_from(["tdln", "dl", "-u", "u", "--filter", "x"]).is_err());
    assert!(Cli::try_parse_from(["tdln", "chat", "ls", "--filter", "x"]).is_err());
    assert!(Cli::try_parse_from(["tdln", "chat", "export", "--filter", "x"]).is_err());
    let fwd_topic = Cli::try_parse_from([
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
    assert!(Cli::try_parse_from(["tdln", "recover"]).is_err());
    assert!(Cli::command().find_subcommand("migrate").is_none());
    let migrate_parsed = Cli::try_parse_from(["tdln", "migrate"]).expect("external fallback");
    assert!(matches!(migrate_parsed.command, Commands::External(_)));
    assert!(Cli::try_parse_from(["tdln", "dl", "-u", "u", "--json", "--jsonl"]).is_err());
    assert!(Cli::try_parse_from(["tdln", "completion", "invalid_shell"]).is_err());
    assert!(
        Cli::try_parse_from(["tdln", "login", "--account-index", "0", "--user-id", "42"]).is_err()
    );
    assert!(
        Cli::try_parse_from(["tdln", "chat", "export", "--topic", "1", "--reply", "2"]).is_err()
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
        ..base.clone()
    };
    assert!(parse_export_type(&last_two).is_err());

    let last_zero = ChatExportArgs {
        export_type: ChatExportTypeArg::Last,
        input: vec![0],
        ..base
    };
    let err = parse_export_type(&last_zero).expect_err("last 0");
    assert!(
        err.to_string().contains("got 0"),
        "error should name the offending value: {err}"
    );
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

    #[cfg(feature = "mcp")]
    {
        let mcp = bash
            .lines()
            .find(|line| line.contains("--allow-send"))
            .expect("MCP options");
        assert!(!mcp.contains("--ns") && !mcp.contains("--debug"), "{mcp}");
        assert!(
            bash.lines()
                .any(|line| line.contains("--url") && line.contains("--ns"))
        );
    }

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
    let dbg_before = Cli::try_parse_from(["tdln", "--debug", "version"]).expect("--debug version");
    assert!(dbg_before.global.debug);
    assert!(matches!(dbg_before.command, Commands::Version(_)));

    let dbg_after = Cli::try_parse_from(["tdln", "version", "--debug"]).expect("version --debug");
    assert!(dbg_after.global.debug);

    let ps_before = Cli::try_parse_from(["tdln", "--disable-progress-ps", "version"])
        .expect("--disable-progress-ps version");
    assert!(ps_before.global.disable_progress_ps);
    assert!(matches!(ps_before.command, Commands::Version(_)));

    let ps_after = Cli::try_parse_from(["tdln", "version", "--disable-progress-ps"])
        .expect("version --disable-progress-ps");
    assert!(ps_after.global.disable_progress_ps);

    // ArgAction::SetTrue takes no positional CLI argument
    let no_pos = Cli::try_parse_from(["tdln", "--debug", "doctor"]).expect("--debug doctor");
    assert!(no_pos.global.debug);
    assert!(matches!(no_pos.command, Commands::Doctor(_)));
}

#[test]
fn negative_peer_ids_parse_without_swallowing_flags() {
    let up_chat =
        Cli::try_parse_from(["tdln", "up", "-p", "a.bin", "-c", "-1000000002001"]).expect("up -c");
    match up_chat.command {
        Commands::Upload(u) => assert_eq!(u.chat.as_deref(), Some("-1000000002001")),
        other => panic!("unexpected command: {other:?}"),
    }

    let fwd_to = Cli::try_parse_from([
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

    let chat_export = Cli::try_parse_from(["tdln", "chat", "export", "-c", "-1000000002001"])
        .expect("chat export -c");
    match chat_export.command {
        Commands::Chat(c) => match c.command {
            ChatCommands::Export(e) => assert_eq!(e.chat.as_deref(), Some("-1000000002001")),
            other => panic!("unexpected chat command: {other:?}"),
        },
        other => panic!("unexpected command: {other:?}"),
    }

    let chat_users =
        Cli::try_parse_from(["tdln", "chat", "users", "-c", "-3001"]).expect("chat users -c");
    match chat_users.command {
        Commands::Chat(c) => match c.command {
            ChatCommands::Users(u) => assert_eq!(u.chat.as_deref(), Some("-3001")),
            other => panic!("unexpected chat command: {other:?}"),
        },
        other => panic!("unexpected command: {other:?}"),
    }

    // `allow_negative_numbers = true` must NOT swallow subsequent long/short flags.
    assert!(
        Cli::try_parse_from([
            "tdln",
            "forward",
            "--from",
            "https://t.me/c/2001/11",
            "--to",
            "--dry-run",
        ])
        .is_err()
    );
    assert!(Cli::try_parse_from(["tdln", "up", "-p", "a.bin", "-c", "--photo"]).is_err());
    assert!(Cli::try_parse_from(["tdln", "chat", "export", "-c", "--raw"]).is_err());
    assert!(Cli::try_parse_from(["tdln", "chat", "users", "-c", "--raw"]).is_err());
}

#[test]
fn legacy_storage_specs_and_removed_migrate_command_are_rejected() {
    for bad_spec in [
        "bolt",
        "bbolt",
        "file",
        "type=bolt,path=/tmp/legacy_bolt",
        "type=file,path=/tmp/legacy_file.json",
    ] {
        // `--storage` or `TDLN_STORAGE`: clap delivers either one here.
        let globals = GlobalArgs {
            storage: Some(bad_spec.to_string()),
            ..GlobalArgs::default()
        };
        let err =
            build_app_config_with(&globals, |_| None).expect_err("legacy storage spec must fail");
        assert_eq!(
            err.exit_code(None),
            CliExit::Usage,
            "expected CliExit::Usage for TDLN_STORAGE={bad_spec}"
        );
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let legacy_env = tdln_with_data(tmp.path(), tmp.path())
        .args(["account", "ls"])
        .env("TDLN_NO_SYSTEM_PROXY", "1")
        .env("TDLN_STORAGE", "type=bolt,path=/tmp/legacy_bolt")
        .output()
        .expect("run tdln with a legacy TDLN_STORAGE");
    assert_eq!(legacy_env.status.code(), Some(2));
    let migrate_out = tdln_with_data(tmp.path(), tmp.path())
        .arg("migrate")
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
        let parsed = Cli::try_parse_from(["tdln", "tui"]).expect("tui subcommand enabled");
        assert!(matches!(parsed.command, Commands::Tui(_)));
    }
    #[cfg(not(feature = "tui"))]
    {
        assert!(Cli::command().find_subcommand("tui").is_none());
        let parsed =
            Cli::try_parse_from(["tdln", "tui"]).expect("external fallback without tui feature");
        assert!(matches!(parsed.command, Commands::External(_)));
    }

    #[cfg(feature = "serve")]
    {
        let parsed = Cli::try_parse_from(["tdln", "dl", "-u", "u", "--serve", "--port", "9090"])
            .expect("dl --serve enabled");
        match parsed.command {
            Commands::Download(dl) => {
                assert!(dl.serve);
                assert_eq!(dl.port, 9090);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        // --serve rejects download-only filter and disk-write flags instead of silently ignoring them.
        // --port without --serve is rejected instead of silently ignored.
        assert!(Cli::try_parse_from(["tdln", "dl", "-u", "u", "--port", "9090"]).is_err());
        // Plain dl without --port still parses using the default port value.
        assert!(Cli::try_parse_from(["tdln", "dl", "-u", "u"]).is_ok());

        for bad in [
            vec!["tdln", "dl", "-c", "me", "--serve"],
            vec!["tdln", "dl", "-u", "u", "--serve", "--topic", "1"],
            vec!["tdln", "dl", "-u", "u", "--serve", "--incremental"],
            vec!["tdln", "dl", "-u", "u", "--serve", "--watch", "5"],
            vec!["tdln", "dl", "-u", "u", "--serve", "--group"],
            vec!["tdln", "dl", "-u", "u", "--serve", "--mime", "video/"],
            vec!["tdln", "dl", "-u", "u", "--serve", "-i", "mp4"],
            vec!["tdln", "dl", "-u", "u", "--serve", "-e", "jpg"],
            vec!["tdln", "dl", "-u", "u", "--serve", "--min-size", "1024"],
            vec!["tdln", "dl", "-u", "u", "--serve", "--max-size", "4096"],
            vec![
                "tdln",
                "dl",
                "-u",
                "u",
                "--serve",
                "--video-quality",
                "720p",
            ],
            vec!["tdln", "dl", "-u", "u", "--serve", "--rewrite-ext"],
            vec!["tdln", "dl", "-u", "u", "--serve", "--skip-same"],
            vec!["tdln", "dl", "-u", "u", "--serve", "--desc"],
            vec!["tdln", "dl", "-u", "u", "--serve", "--continue"],
            vec!["tdln", "dl", "-u", "u", "--serve", "--restart"],
            vec!["tdln", "dl", "-u", "u", "--serve", "--overwrite"],
        ] {
            assert!(
                Cli::try_parse_from(bad.clone()).is_err(),
                "expected --serve conflict for {bad:?}"
            );
        }
    }
    #[cfg(not(feature = "serve"))]
    {
        assert!(Cli::try_parse_from(["tdln", "dl", "-u", "u", "--serve"]).is_err());
        assert!(Cli::try_parse_from(["tdln", "dl", "-u", "u", "--port", "9090"]).is_err());
    }
}

#[test]
fn root_version_flag_coexists_with_update_version_flag() {
    for flag in ["--version", "-V"] {
        let err = Cli::try_parse_from(["tdln", flag]).expect_err("displays version");
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion, "{flag}");
        assert_eq!(
            err.to_string(),
            format!("tdln {}\n", env!("CARGO_PKG_VERSION")),
            "{flag}"
        );
    }

    for args in [
        ["tdln", "update", "-v", "v0.1.6", "--dry-run"],
        ["tdln", "update", "--version", "v0.1.6", "--dry-run"],
    ] {
        let parsed = Cli::try_parse_from(args).expect("update version flag");
        match parsed.command {
            Commands::Update(u) => {
                assert_eq!(u.version.as_deref(), Some("v0.1.6"));
                assert!(u.dry_run);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}

#[test]
fn backup_and_recover_bind_hidden_passphrase_env_var() {
    let cmd = Cli::command();
    for sub in ["backup", "recover"] {
        let arg = cmd
            .find_subcommand(sub)
            .and_then(|c| c.get_arguments().find(|a| a.get_id() == "passphrase"))
            .unwrap_or_else(|| panic!("{sub} has --passphrase"));
        assert_eq!(
            arg.get_env().and_then(|e| e.to_str()),
            Some("TDLN_BACKUP_PASSPHRASE"),
            "{sub}"
        );
        assert!(
            arg.is_hide_env_values_set(),
            "{sub} --passphrase must hide env values in --help"
        );
    }
}

#[test]
fn doctor_strict_flag_parses() {
    let default = Cli::try_parse_from(["tdln", "doctor"]).expect("doctor default");
    match default.command {
        Commands::Doctor(d) => assert!(!d.strict),
        other => panic!("unexpected command: {other:?}"),
    }

    let strict =
        Cli::try_parse_from(["tdln", "doctor", "--strict", "--json"]).expect("doctor strict");
    assert!(strict.global.json);
    match strict.command {
        Commands::Doctor(d) => assert!(d.strict),
        other => panic!("unexpected command: {other:?}"),
    }
}

mod configuration;
