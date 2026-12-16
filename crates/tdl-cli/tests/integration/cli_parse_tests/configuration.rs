use super::*;

#[test]
fn env_and_cli_precedence_with_api_profile_override() {
    // Every flag-backed variable reaches the config through `GlobalArgs` (clap reads the
    // flag, else its `TDLN_*` variable), so `globals` here stands for "flag or env". The env
    // closure supplies only variables without a flag; flag-backed ones in it must be ignored,
    // or an invalid variable could reject a valid flag.
    let env_map: HashMap<&str, &str> = HashMap::from([
        ("TDLN_NS", "../env_ns"),
        ("TDLN_STORAGE", "bolt"),
        ("TDLN_PROXY", "http://"),
        ("TDLN_THREADS", "100"),
        ("TDLN_DEBUG", "y"),
        ("TDLN_DISABLE_PROGRESS_PS", "maybe"),
        ("TDLN_API_ID", "123456"),
        ("TDLN_API_HASH", "custom_hash_abc"),
        ("TDLN_MTPROTO_ENDPOINT", "127.0.0.1:19999"),
    ]);

    let globals = GlobalArgs {
        ns: Some("cli_ns".to_string()),
        storage: Some("type=sqlite,path=/tmp/tdln.sqlite".to_string()),
        proxy: Some("socks5://u:p@127.0.0.1:1080".to_string()),
        threads: Some(8),
        limit: Some(4),
        pool: Some(12),
        delay: Some("250ms".to_string()),
        reconnect_timeout: Some("0".to_string()),
        size: Some(262_144),
        template: Some("{{ .FileName }}".to_string()),
        debug: true,
        disable_progress_ps: true,
        ..GlobalArgs::default()
    };

    let app = build_app_config_with(&globals, |k| env_map.get(k).map(|s| (*s).to_string()))
        .expect("build_app_config_with");

    assert_eq!(app.namespace.as_str(), "cli_ns");
    assert_eq!(app.threads, 8);
    assert_eq!(app.limit, 4);
    assert_eq!(app.pool_size, 12);
    assert_eq!(app.delay, Duration::from_millis(250));
    assert_eq!(app.part_size, 262_144);
    assert_eq!(app.dl_template, "{{ .FileName }}");
    assert_eq!(app.reconnect_timeout, None);
    assert!(app.debug);
    assert!(app.disable_progress_ps);
    assert_eq!(app.storage.kind, StorageKind::Sqlite);
    assert_eq!(app.storage.path, Some(PathBuf::from("/tmp/tdln.sqlite")));
    assert!(matches!(app.proxy, ProxyConfig::Socks5 { port: 1080, .. }));
    // Variables without a flag still override the defaults.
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

    // With no flag or flag-backed variable set, the defaults stand.
    let defaults = build_app_config_with(&GlobalArgs::default(), |k| {
        env_map
            .get(k)
            .filter(|_| !k.starts_with("TDLN_API_"))
            .map(|s| (*s).to_string())
    })
    .expect("defaults");
    assert_eq!(defaults.namespace.as_str(), "default");
    assert_eq!(defaults.threads, 4);
    assert!(!defaults.debug);
    assert!(matches!(defaults.proxy, ProxyConfig::Direct));
}

/// clap is the only reader of the flag-backed `TDLN_*` variables, so each global flag must
/// keep its variable: a dropped `env = "…"` would silently ignore that variable.
#[test]
fn every_global_flag_keeps_its_tdln_variable() {
    let cmd = Cli::command();
    let bound: HashMap<String, String> = cmd
        .get_arguments()
        .filter_map(|a| {
            let env = a.get_env()?.to_str()?.to_string();
            Some((a.get_id().to_string(), env))
        })
        .collect();
    let expected = [
        ("ns", "TDLN_NS"),
        ("storage", "TDLN_STORAGE"),
        ("proxy", "TDLN_PROXY"),
        ("ntp", "TDLN_NTP"),
        ("reconnect_timeout", "TDLN_RECONNECT_TIMEOUT"),
        ("threads", "TDLN_THREADS"),
        ("limit", "TDLN_LIMIT"),
        ("pool", "TDLN_POOL"),
        ("delay", "TDLN_DELAY"),
        ("size", "TDLN_SIZE"),
        ("template", "TDLN_TEMPLATE"),
        ("debug", "TDLN_DEBUG"),
        ("disable_progress_ps", "TDLN_DISABLE_PROGRESS_PS"),
    ];
    for (id, env) in expected {
        assert_eq!(bound.get(id).map(String::as_str), Some(env), "--{id}");
    }
    assert_eq!(
        bound.len(),
        expected.len(),
        "unexpected bindings: {bound:?}"
    );
}

#[test]
fn download_dir_comes_from_the_flag_or_tdln_download_dir() {
    let cmd = Cli::command();
    let mut subs = vec!["download"];
    if cfg!(feature = "tui") {
        subs.push("tui");
    }
    for sub in subs {
        let dir = cmd
            .find_subcommand(sub)
            .and_then(|c| c.get_arguments().find(|a| a.get_id() == "dir"))
            .unwrap_or_else(|| panic!("{sub} has --dir"));
        assert_eq!(
            dir.get_env().and_then(|e| e.to_str()),
            Some("TDLN_DOWNLOAD_DIR"),
            "{sub}"
        );
        assert_eq!(dir.get_short(), Some('d'), "{sub}");
    }
    #[cfg(feature = "tui")]
    match Cli::try_parse_from(["tdln", "tui", "-d", "/tmp/media"]).map(|c| c.command) {
        Ok(Commands::Tui(args)) => assert_eq!(args.dir, PathBuf::from("/tmp/media")),
        other => panic!("unexpected parse: {other:?}"),
    }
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
fn blank_flags_keep_defaults_and_template_preserves_spaces() {
    let globals = GlobalArgs {
        storage: Some(" ".into()),
        proxy: Some("\t".into()),
        reconnect_timeout: Some(" ".into()),
        delay: Some(" ".into()),
        template: Some("   ".into()),
        ntp: Some(" ".into()),
        ..GlobalArgs::default()
    };
    let defaults = tdl_core::AppConfig::default();
    let app = build_app_config_with(&globals, |_| None).expect("blank flags");
    assert_eq!(app.storage, defaults.storage);
    assert_eq!(app.proxy, defaults.proxy);
    assert_eq!(app.reconnect_timeout, defaults.reconnect_timeout);
    assert_eq!(app.delay, defaults.delay);
    assert_eq!(app.dl_template, defaults.dl_template);
    assert_eq!(app.ntp_server, None);

    let globals = GlobalArgs {
        template: Some(" {{ .FileName }} ".into()),
        ntp: Some(" time.example.org ".into()),
        verbose: true,
        ..globals
    };
    let app = build_app_config_with(&globals, |_| None).expect("padded flags");
    assert_eq!(app.dl_template, " {{ .FileName }} ");
    assert_eq!(app.ntp_server.as_deref(), Some("time.example.org"));
    assert!(app.debug);
}

#[test]
fn partial_or_malformed_api_id_and_hash_return_usage_error() {
    let globals = GlobalArgs::default();

    for (id, hash, message) in [
        (Some("not_an_int"), None, "invalid TDLN_API_ID"),
        (Some("12345"), None, "TDLN_API_HASH must be set"),
        (Some("12345"), Some("   "), "TDLN_API_HASH must be set"),
        (None, Some("custom_hash_only"), "TDLN_API_ID must be set"),
        (Some("0"), Some("custom_hash"), "must be > 0"),
        (Some("-5"), Some("custom_hash"), "must be > 0"),
    ] {
        let err = build_app_config_with(&globals, |k| match k {
            "TDLN_API_ID" => id.map(str::to_owned),
            "TDLN_API_HASH" => hash.map(str::to_owned),
            _ => None,
        })
        .expect_err("partial or malformed TDLN_API_ID/HASH must fail");
        assert!(err.to_string().contains(message), "{err}");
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

    let tmp = tempfile::tempdir().expect("tempdir");
    for bad_ns in ["", "   "] {
        let out = tdln_with_data(tmp.path(), tmp.path())
            .args(["-n", bad_ns, "account", "ls"])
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
