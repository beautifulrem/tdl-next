use std::collections::HashMap;

use super::http::MAX_CUSTOM_CA_PEM_BYTES;
use super::*;

#[test]
fn namespace_validation_rejects_traversal_and_invalid_chars() {
    assert_eq!(Namespace::default().as_str(), "default");
    assert!(Namespace::new("work_1.prod-2").is_ok());
    for bad in [
        "",
        "../evil",
        "a/../b",
        "a/b",
        "a\\b",
        ".hidden",
        "-dash",
        "has space",
        "has\0nul",
        &"a".repeat(65),
    ] {
        assert!(Namespace::new(bad).is_err(), "expected err for {bad:?}");
    }
}

#[test]
fn debug_redacts_secrets() {
    let mut cfg = AppConfig {
        proxy: ProxyConfig::from_url("https://alice:topsecret@proxy.example:443").expect("proxy"),
        app_profile: AppProfile::custom(12345, "my_secret_hash_xyz").expect("profile"),
        ..AppConfig::default()
    };
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("topsecret"));
    assert!(!dbg.contains("my_secret_hash_xyz"));
    assert!(dbg.contains("[REDACTED]"));

    cfg.proxy = ProxyConfig::from_url("socks5://bob:hunter2@127.0.0.1:1080").expect("socks");
    let dbg2 = format!("{cfg:?}");
    assert!(!dbg2.contains("hunter2"));
    assert!(!dbg2.contains("my_secret_hash_xyz"));
}

#[test]
fn invalid_environment_leaves_the_active_config_intact() {
    for (key, value) in [
        ("TDLN_MTPROTO_ENDPOINT", "invalid"),
        ("TDLN_UPDATE_BASE_URL", "invalid"),
        ("TDLN_READ_ONLY", "maybe"),
        ("TDLN_ALLOWED_CHATS", "-1001234567890,@name"),
        ("TDLN_ALLOWED_CHATS", "user:"),
        ("TDLN_ALLOWED_CHATS", "1234"),
        ("TDLN_ALLOWED_CHATS", "user:0"),
        ("TDLN_ALLOWED_CHATS", "user:042"),
        ("TDLN_ALLOWED_CHATS", "-9223372036854775808"),
        ("TDLN_ALLOWED_CHATS", " "),
        ("TDLN_ALLOWED_CHATS", ","),
        ("TDLN_ALLOWED_DIRS", "downloads"),
        ("TDLN_ALLOWED_DIRS", ""),
    ] {
        let mut config = AppConfig::default();
        let original = config.clone();
        let result = config.apply_env_with(|name| match name {
            "TDLN_DATA_DIR" => Some("new-dir".into()),
            _ if name == key => Some(value.into()),
            _ => None,
        });
        assert!(result.is_err(), "{key}");
        assert_eq!(config, original, "{key}");
    }
}

#[test]
fn read_only_is_off_unless_the_variable_turns_it_on() {
    for (value, expected) in [
        (None, false),
        (Some(""), false),
        (Some("0"), false),
        (Some("1"), true),
        (Some(" On "), true),
    ] {
        let mut config = AppConfig::default();
        config
            .apply_env_with(|name| {
                value
                    .filter(|_| name == "TDLN_READ_ONLY")
                    .map(str::to_owned)
            })
            .expect("env");
        assert_eq!(config.read_only, expected, "{value:?}");
    }
}

#[test]
fn allowed_chats_are_the_listed_targets_or_no_limit() {
    let parse = |value: Option<&str>| {
        let mut config = AppConfig::default();
        config
            .apply_env_with(|name| {
                value
                    .filter(|_| name == "TDLN_ALLOWED_CHATS")
                    .map(str::to_owned)
            })
            .expect("env");
        config.allowed_chats
    };
    assert_eq!(parse(None), None);
    assert_eq!(
        parse(Some("-1001234567890, user:42 ,-77,")),
        Some(vec![
            "-1001234567890".into(),
            "user:42".into(),
            "-77".into()
        ])
    );
}

#[test]
fn unavailable_ca_does_not_replace_the_active_proxy() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = AppConfig {
        custom_ca_pem_path: Some(dir.path().join("missing.pem")),
        ..AppConfig::default()
    };
    let proxy = ProxyConfig::from_url("https://proxy.local:9443").expect("proxy");
    assert!(config.set_proxy(proxy).is_err());
    assert_eq!(config.proxy, ProxyConfig::Direct);
}

#[test]
fn core_ignores_flag_backed_environment_variables() {
    // Variables backing a flag are the CLI parser's to read, so a flag can override them;
    // the core leaves them alone. `tdl-cli`'s `env_and_cli_precedence_with_api_profile_override`
    // covers how their values are applied.
    let flag_env: HashMap<&str, &str> = HashMap::from([
        ("TDLN_NS", "prod.account"),
        ("TDLN_RECONNECT_TIMEOUT", "0"),
        ("TDLN_THREADS", "100"),
        ("TDLN_LIMIT", "4"),
        ("TDLN_POOL", "16"),
        ("TDLN_DELAY", "250ms"),
        ("TDLN_SIZE", "262144"),
        ("TDLN_TEMPLATE", "{{ .FileName }}"),
        ("TDLN_DEBUG", "y"),
        ("TDLN_DISABLE_PROGRESS_PS", "maybe"),
        ("TDLN_PROXY", "https://proxy.example:8443"),
        ("TDLN_STORAGE", "bolt"),
        ("TDLN_NTP", "pool.ntp.org"),
    ]);
    let mut cfg = AppConfig::default();
    cfg.apply_env_with(|k| flag_env.get(k).map(|v| (*v).to_string()))
        .expect("flag-backed variables are not read here");
    assert_eq!(cfg, AppConfig::default());
}

#[test]
fn go_durations_preserve_whole_nanoseconds() {
    for (input, expected) in [
        ("0", Duration::ZERO),
        (" +0 ", Duration::ZERO),
        ("5m", Duration::from_secs(300)),
        ("1h30m15s", Duration::from_secs(5415)),
        ("200ms", Duration::from_millis(200)),
        ("1.5s", Duration::from_millis(1500)),
        ("+1.us.25µs1μs", Duration::from_nanos(2250)),
        ("18446744073709551615.999999999s", Duration::MAX),
        ("0.00000000009m", Duration::from_nanos(5)),
        ("0.0000000000005h", Duration::from_nanos(1)),
        ("1.00000000009m0.999ns", Duration::new(60, 5)),
    ] {
        assert_eq!(parse_go_duration(input).expect(input), expected, "{input}");
    }
}

#[test]
fn invalid_or_out_of_range_durations_are_rejected() {
    for input in [
        "",
        "+",
        "-5s",
        "5",
        "s",
        ".s",
        "1..2s",
        "5d",
        "1h30",
        "1m 1s",
        "18446744073709551616s",
        "18446744073709551615.999999999s1ns",
        "340282366920938463463374607431768211455h",
        "340282366920938463463374607431768211455ns1ns",
    ] {
        assert!(parse_go_duration(input).is_err(), "{input}");
    }
}

#[test]
fn env_bool_accepts_the_documented_spellings_only() {
    for raw in ["1", "true", "YES", " on "] {
        assert!(parse_env_bool(raw, "TDLN_X").expect(raw), "{raw}");
    }
    for raw in ["0", "False", "no", "off"] {
        assert!(!parse_env_bool(raw, "TDLN_X").expect(raw), "{raw}");
    }
    let err = parse_env_bool("maybe", "TDLN_X").expect_err("not a boolean");
    assert!(
        matches!(&err, CoreError::InvalidConfig(msg) if msg.contains("TDLN_X") && msg.contains("maybe")),
        "{err:?}"
    );
}

#[test]
fn rejects_disabled_tls_verify() {
    let cfg = AppConfig {
        proxy: ProxyConfig::HttpConnect {
            host: "proxy.example".into(),
            port: 443,
            username: None,
            password: None,
            tls: true,
            tls_verify: false,
            custom_ca_pem: None,
        },
        ..AppConfig::default()
    };
    assert!(cfg.validate().is_err());
}

#[test]
fn proxy_ca_precedence_order_independence_and_harness_envs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ca_primary = dir.path().join("ca_primary.pem");
    let ca_fallback = dir.path().join("ca_fallback.pem");
    std::fs::write(&ca_primary, b"PRIMARY_CA_BYTES").expect("write primary");
    std::fs::write(&ca_fallback, b"FALLBACK_CA_BYTES").expect("write fallback");

    // 1. TDLN_PROXY_CA takes precedence over TDLN_PROXY_CA_PEM and propagates regardless of ordering:
    //    onto a proxy set before the env is applied, and (in 2.) onto one set afterwards.
    let env1: HashMap<&str, String> = HashMap::from([
        ("TDLN_PROXY_CA", ca_primary.display().to_string()),
        ("TDLN_PROXY_CA_PEM", ca_fallback.display().to_string()),
        ("TDLN_MTPROTO_ENDPOINT", "127.0.0.1:19443".to_string()),
        ("TDLN_TEST_DC_PUBKEY", "DC_PEM".to_string()),
        ("TDLN_TEST_CDN_PUBKEY", "CDN_PEM".to_string()),
        ("TDLN_UPDATE_BASE_URL", "http://127.0.0.1:9000".to_string()),
    ]);
    let mut cfg1 = AppConfig {
        proxy: ProxyConfig::from_url("https://127.0.0.1:8443").expect("proxy"),
        ..AppConfig::default()
    };
    cfg1.apply_env_with(|k| env1.get(k).cloned())
        .expect("apply env1");
    assert_eq!(
        cfg1.mtproto_endpoint,
        Some("127.0.0.1:19443".parse().expect("addr"))
    );
    assert_eq!(cfg1.test_dc_pubkey.as_deref(), Some("DC_PEM"));
    assert_eq!(cfg1.test_cdn_pubkey.as_deref(), Some("CDN_PEM"));
    assert_eq!(
        cfg1.update_base_url.as_deref(),
        Some("http://127.0.0.1:9000")
    );
    assert!(matches!(
        &cfg1.proxy,
        ProxyConfig::HttpConnect {
            tls: true,
            tls_verify: true,
            custom_ca_pem: Some(bytes),
            ..
        } if bytes == b"PRIMARY_CA_BYTES"
    ));

    // 2. Fallback to TDLN_PROXY_CA_PEM and subsequent CLI set_proxy() retains CA while keeping tls_verify=true.
    let env2: HashMap<&str, String> =
        HashMap::from([("TDLN_PROXY_CA_PEM", ca_fallback.display().to_string())]);
    let mut cfg2 = AppConfig::default();
    cfg2.apply_env_with(|k| env2.get(k).cloned())
        .expect("apply env2");
    cfg2.set_proxy(ProxyConfig::from_url("https://proxy.local:9443").expect("proxy"))
        .expect("set_proxy");
    assert!(matches!(
        &cfg2.proxy,
        ProxyConfig::HttpConnect {
            tls: true,
            tls_verify: true,
            custom_ca_pem: Some(bytes),
            ..
        } if bytes == b"FALLBACK_CA_BYTES"
    ));

    // 3. Rejects invalid update_base_url (redacting credentials on both valid and malformed URLs)
    // and invalid mtproto_endpoint.
    for raw_url in [
        "ftp://alice:s3cret@bad.example/rel",
        "https://alice:s3cret@bad host:99999/rel",
        "https://alice:p@ss@host:badport/rel",
        "https://alice:s3cret@[::1/rel",
    ] {
        let bad_url_env: HashMap<&str, String> =
            HashMap::from([("TDLN_UPDATE_BASE_URL", raw_url.to_string())]);
        let mut bad_cfg = AppConfig::default();
        let url_err = bad_cfg
            .apply_env_with(|k| bad_url_env.get(k).cloned())
            .expect_err("invalid update_base_url must fail");
        let url_err_msg = url_err.to_string();
        assert!(
            !url_err_msg.contains("alice")
                && !url_err_msg.contains("s3cret")
                && !url_err_msg.contains("p@ss"),
            "leaked credentials for {raw_url}: {url_err_msg}"
        );
    }
    assert_eq!(
        redact_url_credentials("https://bad host/path?email=user@example.com"),
        "https://bad host/path?email=user@example.com"
    );
    let dbg_cfg = AppConfig {
        update_base_url: Some("https://bob:hunter2@bad host:badport/rel".to_string()),
        ..AppConfig::default()
    };
    let dbg = format!("{dbg_cfg:?}");
    assert!(!dbg.contains("bob") && !dbg.contains("hunter2"), "{dbg}");

    // Empty HOME falls back to non-empty USERPROFILE.
    assert_eq!(
        home_dir_from(|k| match k {
            "HOME" => Some(std::ffi::OsString::new()),
            "USERPROFILE" => Some(std::ffi::OsString::from("/fallback/profile")),
            _ => None,
        }),
        Some(PathBuf::from("/fallback/profile"))
    );
    assert_eq!(
        home_dir_from(|k| match k {
            "HOME" => Some(std::ffi::OsString::new()),
            "USERPROFILE" => Some(std::ffi::OsString::new()),
            _ => None,
        }),
        None
    );

    // 4. Rejects non-file and oversized custom CA PEM paths.
    assert!(read_bounded_ca_pem(dir.path()).is_err());
    let oversized = dir.path().join("huge.pem");
    std::fs::write(&oversized, vec![b'A'; MAX_CUSTOM_CA_PEM_BYTES + 1]).expect("write oversized");
    assert!(read_bounded_ca_pem(&oversized).is_err());

    let bad_ep_env: HashMap<&str, String> =
        HashMap::from([("TDLN_MTPROTO_ENDPOINT", "not-an-addr".to_string())]);
    assert!(
        AppConfig::default()
            .apply_env_with(|k| bad_ep_env.get(k).cloned())
            .is_err()
    );
}

#[test]
fn read_bounded_ca_pem_allows_symlinks_to_regular_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("ca.pem");
    std::fs::write(&target, b"ca-bundle").expect("write ca");
    let link = dir.path().join("ca-link.pem");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &link).expect("symlink");
    #[cfg(windows)]
    if std::os::windows::fs::symlink_file(&target, &link).is_err() {
        return;
    }
    assert_eq!(read_bounded_ca_pem(&link).expect("read ca"), b"ca-bundle");
}

#[cfg(unix)]
#[test]
fn read_bounded_ca_pem_rejects_fifo_without_blocking() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fifo = dir.path().join("ca.fifo");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo");
    assert!(status.success(), "mkfifo failed: {status}");
    let err = read_bounded_ca_pem(&fifo).expect_err("FIFO must be rejected");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn storage_config_accepts_sqlite_and_rejects_legacy_kinds() {
    let bare = StorageConfig::parse("sqlite").expect("bare sqlite");
    assert_eq!(bare.kind, StorageKind::Sqlite);
    assert_eq!(bare.path, None);

    let typed = StorageConfig::parse("type=sqlite,path=/tmp/tdln.sqlite").expect("typed sqlite");
    assert_eq!(typed.kind, StorageKind::Sqlite);
    assert_eq!(typed.path, Some(PathBuf::from("/tmp/tdln.sqlite")));

    for legacy in [
        "bolt",
        "bbolt",
        "file",
        "type=bolt,path=/tmp/x",
        "type=bbolt",
        "type=file,path=/tmp/y",
    ] {
        let err = StorageConfig::parse(legacy).expect_err("legacy storage kind must be rejected");
        assert!(
            matches!(err, CoreError::InvalidConfig(_)),
            "expected InvalidConfig for {legacy}, got {err:?}"
        );
    }
}

#[test]
fn worker_counts_outside_1_to_64_name_the_setting() {
    for name in ["threads", "limit", "pool_size"] {
        let with = |value: usize| {
            let mut cfg = AppConfig::default();
            match name {
                "threads" => cfg.threads = value,
                "limit" => cfg.limit = value,
                _ => cfg.pool_size = value,
            }
            cfg.validate()
        };
        assert!(with(1).is_ok() && with(64).is_ok(), "{name}");
        for value in [0, 65] {
            assert_eq!(
                with(value),
                Err(CoreError::InvalidConfig(format!(
                    "{name} must be in 1..=64, got {value}"
                ))),
            );
        }
    }
}

#[test]
fn validate_rejects_zero_proxy_port() {
    for proxy in [
        ProxyConfig::Socks5 {
            host: "127.0.0.1".to_string(),
            port: 0,
            username: None,
            password: None,
            remote_dns: true,
        },
        ProxyConfig::HttpConnect {
            host: "127.0.0.1".to_string(),
            port: 0,
            username: None,
            password: None,
            tls: false,
            tls_verify: true,
            custom_ca_pem: None,
        },
    ] {
        let cfg = AppConfig {
            proxy,
            ..AppConfig::default()
        };
        assert_eq!(
            cfg.validate(),
            Err(CoreError::InvalidConfig(
                "proxy port must be in 1..=65535".to_string()
            ))
        );
    }
}

#[test]
fn validate_rejects_oversized_socks5_credentials() {
    let over = "x".repeat(256);
    for (username, password) in [(Some(over.clone()), None), (None, Some(over))] {
        let cfg = AppConfig {
            proxy: ProxyConfig::Socks5 {
                host: "127.0.0.1".to_string(),
                port: 1080,
                username,
                password,
                remote_dns: true,
            },
            ..AppConfig::default()
        };
        assert!(matches!(
            cfg.validate(),
            Err(CoreError::InvalidConfig(msg)) if msg.contains("255")
        ));
    }
}

#[test]
fn redact_url_credentials_strips_userinfo_across_malformed_slash_forms() {
    for (input, expected) in [
        (
            "https://alice:s3cret@bad host:99999/rel",
            "https://bad host:99999/rel",
        ),
        (
            "https:///alice:s3cret@bad host:99999/rel",
            "https:///bad host:99999/rel",
        ),
        (
            "https:/alice:s3cret@bad host:99999/rel",
            "https:/bad host:99999/rel",
        ),
        (
            "http:alice:s3cret@bad host:99999/rel",
            "http:bad host:99999/rel",
        ),
        (
            "https://\\alice:s3cret@bad host:99999/rel",
            "https://\\bad host:99999/rel",
        ),
        (
            "  socks5:///bob:p@ss@bad host:99999",
            "  socks5:///bad host:99999",
        ),
        (
            "socks5:///alice:s3cret@proxy.example:1080",
            "socks5:///proxy.example:1080",
        ),
        (
            "socks5:/alice:s3cret@proxy.example:1080",
            "socks5:/proxy.example:1080",
        ),
        (
            "socks5://alice:p\\ss@bad host:99999",
            "socks5://bad host:99999",
        ),
        (
            "socks5:///alice:p\\ss@proxy.example:1080",
            "socks5:///proxy.example:1080",
        ),
        (
            "\x01https://alice:s3cret@bad host:99999",
            "\x01https://bad host:99999",
        ),
        (
            "ht\ttp://alice:s3cret@bad host:99999",
            "ht\ttp://bad host:99999",
        ),
        (
            "https:/\t/alice:s3cret@bad host:99999",
            "https:/\t/bad host:99999",
        ),
        ("ws:alice:s3cret@bad host:99999", "ws:bad host:99999"),
        ("wss:alice:s3cret@bad host:99999", "wss:bad host:99999"),
        ("ftp:alice:s3cret@bad host:99999", "ftp:bad host:99999"),
        // Query/non-authority '@' and file/mailto URIs must stay untouched.
        (
            "https://bad host:99999/path?email=a@b",
            "https://bad host:99999/path?email=a@b",
        ),
        ("mailto:alice@example.com", "mailto:alice@example.com"),
        ("file:///alice@corp", "file:///alice@corp"),
    ] {
        let out = redact_url_credentials(input);
        assert_eq!(out, expected, "input={input:?}");
        assert!(
            !out.contains("s3cret"),
            "secret leaked for {input:?}: {out}"
        );
        assert!(!out.contains("p@ss"), "secret leaked for {input:?}: {out}");
        assert!(!out.contains("p\\ss"), "secret leaked for {input:?}: {out}");
    }
}

#[test]
fn allowed_dirs_are_the_listed_folders_or_no_limit() {
    let parse = |value: Option<&std::ffi::OsStr>| {
        let mut config = AppConfig::default();
        config
            .apply_env_with(|name| {
                value
                    .filter(|_| name == "TDLN_ALLOWED_DIRS")
                    .map(|v| v.to_string_lossy().into_owned())
            })
            .expect("env");
        config.allowed_dirs
    };
    assert_eq!(parse(None), None);
    let dirs = [
        std::env::temp_dir().join("in"),
        std::env::temp_dir().join("out"),
    ];
    let joined = std::env::join_paths(&dirs).expect("join");
    assert_eq!(parse(Some(&joined)), Some(dirs.to_vec()));
}
