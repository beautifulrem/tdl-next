use std::collections::HashMap;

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
fn parses_go_durations_and_env_overrides() {
    assert_eq!(parse_go_duration("0").expect("0"), Duration::ZERO);
    assert_eq!(
        parse_go_duration("5m").expect("5m"),
        Duration::from_secs(300)
    );
    assert_eq!(
        parse_go_duration("1h30m15s").expect("1h30m15s"),
        Duration::from_secs(5415)
    );
    assert_eq!(
        parse_go_duration("200ms").expect("200ms"),
        Duration::from_millis(200)
    );
    assert_eq!(
        parse_go_duration("1.5s").expect("1.5s"),
        Duration::from_millis(1500)
    );
    assert!(parse_go_duration("-5s").is_err());

    let env: HashMap<&str, &str> = HashMap::from([
        ("TDLN_NS", "prod.account"),
        ("TDLN_RECONNECT_TIMEOUT", "0"),
        ("TDLN_THREADS", "8"),
        ("TDLN_LIMIT", "4"),
        ("TDLN_POOL", "16"),
        ("TDLN_DELAY", "250ms"),
        ("TDLN_SIZE", "262144"),
        ("TDLN_DEBUG", "true"),
        ("TDLN_PROXY", "https://proxy.example:8443"),
        ("TDLN_STORAGE", "type=sqlite,path=/tmp/tdln.db"),
    ]);
    let mut cfg = AppConfig::default();
    cfg.apply_env_with(|k| env.get(k).map(|v| (*v).to_string()))
        .expect("apply env");

    assert_eq!(cfg.namespace.as_str(), "prod.account");
    assert_eq!(cfg.reconnect_timeout, None);
    assert_eq!(cfg.threads, 8);
    assert_eq!(cfg.limit, 4);
    assert_eq!(cfg.pool_size, 16);
    assert_eq!(cfg.delay, Duration::from_millis(250));
    assert_eq!(cfg.part_size, 262_144);
    assert!(cfg.debug);
    assert_eq!(cfg.storage.kind, StorageKind::Sqlite);
    assert_eq!(cfg.storage.path, Some(PathBuf::from("/tmp/tdln.db")));
    assert!(matches!(
        cfg.proxy,
        ProxyConfig::HttpConnect {
            tls: true,
            tls_verify: true,
            ..
        }
    ));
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

    // 1. TDLN_PROXY_CA takes precedence over TDLN_PROXY_CA_PEM and propagates regardless of ordering.
    let env1: HashMap<&str, String> = HashMap::from([
        ("TDLN_PROXY", "https://127.0.0.1:8443".to_string()),
        ("TDLN_PROXY_CA", ca_primary.display().to_string()),
        ("TDLN_PROXY_CA_PEM", ca_fallback.display().to_string()),
        ("TDLN_MTPROTO_ENDPOINT", "127.0.0.1:19443".to_string()),
        ("TDLN_TEST_DC_PUBKEY", "DC_PEM".to_string()),
        ("TDLN_TEST_CDN_PUBKEY", "CDN_PEM".to_string()),
        ("TDLN_UPDATE_BASE_URL", "http://127.0.0.1:9000".to_string()),
    ]);
    let mut cfg1 = AppConfig::default();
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

    // 3. Rejects invalid update_base_url and invalid mtproto_endpoint.
    let bad_url_env: HashMap<&str, String> =
        HashMap::from([("TDLN_UPDATE_BASE_URL", "ftp://bad.example/rel".to_string())]);
    let mut bad_cfg = AppConfig::default();
    assert!(
        bad_cfg
            .apply_env_with(|k| bad_url_env.get(k).cloned())
            .is_err()
    );

    let bad_ep_env: HashMap<&str, String> =
        HashMap::from([("TDLN_MTPROTO_ENDPOINT", "not-an-addr".to_string())]);
    assert!(
        bad_cfg
            .apply_env_with(|k| bad_ep_env.get(k).cloned())
            .is_err()
    );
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
fn rejects_out_of_range_pool_size() {
    for bad_pool in [0usize, 65usize] {
        let cfg = AppConfig {
            pool_size: bad_pool,
            ..AppConfig::default()
        };
        assert!(
            matches!(cfg.validate(), Err(CoreError::InvalidConfig(_))),
            "expected InvalidConfig for pool_size={bad_pool}"
        );
    }
    for ok_pool in [1usize, 64usize] {
        let cfg = AppConfig {
            pool_size: ok_pool,
            ..AppConfig::default()
        };
        cfg.validate().expect("valid pool_size");
    }
}
