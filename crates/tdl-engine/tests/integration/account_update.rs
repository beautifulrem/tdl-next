use std::fs;
use std::io::Write;
use std::sync::Arc;

use tdl_core::{AppConfig, ProxyConfig};
use tdl_engine::{
    CancelToken, EngineConfig, EngineError, EngineHandle, InstallChannel, UpdateNotifier,
    UpdateOptions, UpdatePublicKey, extract_binary_from_zip, fetch_latest_stable,
};
use tdl_protocol::{MediaPool, MtprotoBackend};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::{MockHttpsProxy, MockSocks5Proxy, MockTelegramCluster, MockUpdateServer};
use tempfile::tempdir;
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

use crate::common::setup_engine_with_session;

/// Release notices only ever read `/releases/latest`: a repo with nothing but pre-releases
/// offers nothing (where `tdln update` would fall back to the list), and a failed check
/// waits out its backoff instead of asking again on the next command.
#[tokio::test]
async fn release_notices_read_only_the_latest_stable_release() {
    let srv = MockUpdateServer::start(false).await;
    srv.set_tag("v0.2.0-rc.1").await;
    srv.configure_faults(|f| f.prerelease_only = true).await;
    let tmp = tempdir().expect("tempdir");
    let app = AppConfig {
        data_dir: tmp.path().to_path_buf(),
        update_base_url: Some(srv.base_url().to_string()),
        ..AppConfig::default()
    };

    let notifier = UpdateNotifier::new(app.clone(), "0.1.6", InstallChannel::Standalone);
    assert!(notifier.check_due());
    let state = notifier.refresh(&CancelToken::new()).await;
    assert_eq!(state.latest, None);
    assert!(state.checked_at > 0 && state.failed_at == 0);
    assert!(notifier.pending().is_none());
    assert!(!notifier.check_due(), "a day passes before the next check");
    assert_eq!(
        srv.requested_paths().await,
        ["/repos/beautifulrem/tdl-next/releases/latest"]
    );

    srv.configure_faults(|f| f.prerelease_only = false).await;
    srv.set_tag("v0.2.0").await;
    let found = fetch_latest_stable(&app, &CancelToken::new())
        .await
        .expect("stable release");
    assert_eq!(found.as_deref(), Some("0.2.0"));

    // Unreachable: the failure is recorded and the cached answer stays.
    let down = UpdateNotifier::new(
        AppConfig {
            update_base_url: Some("http://127.0.0.1:9".to_string()),
            ..app.clone()
        },
        "0.1.6",
        InstallChannel::Standalone,
    );
    let state = down.refresh(&CancelToken::new()).await;
    assert!(state.failed_at > 0);
    assert!(
        !down.check_due(),
        "an hour passes before retrying a failed check"
    );

    // Canceled: nothing recorded.
    let canceled = CancelToken::new();
    canceled.cancel();
    assert!(matches!(
        fetch_latest_stable(&app, &canceled).await,
        Err(EngineError::Canceled)
    ));
    let before = notifier.state();
    assert_eq!(notifier.refresh(&canceled).await, before);
    assert_eq!(notifier.state(), before);
}

#[tokio::test]
async fn update_check_falls_back_to_newest_prerelease_when_latest_404s() {
    let cluster = MockTelegramCluster::start().await;
    let (_tmp, engine, backend) = setup_engine_with_session(
        cluster.build_client_session(),
        &cluster,
        AppConfig::default(),
    )
    .await;

    let http_srv = MockUpdateServer::start(false).await;
    http_srv.set_tag("v0.2.0-rc.1").await;
    http_srv
        .configure_faults(|f| f.prerelease_only = true)
        .await;

    // No stable release: `/releases/latest` 404s, so the list is used; the `v99.0.0` draft is ignored.
    let check = engine
        .check_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect("check_update falls back to pre-release list");
    assert!(check.update_available);
    assert_eq!(check.latest_version, "0.2.0-rc.1");
    let paths = http_srv.requested_paths().await;
    assert!(paths.contains(&"/repos/beautifulrem/tdl-next/releases/latest".to_string()));
    assert!(paths.contains(&"/repos/beautifulrem/tdl-next/releases".to_string()));

    // An explicit `--version` that 404s must NOT silently fall back to another release.
    let missing_tag = engine
        .check_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                target_version: Some("v0.3.0".to_string()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("missing explicit tag must fail");
    assert!(matches!(missing_tag, EngineError::NotFound(_)));

    // No releases at all: still a clean NotFound.
    http_srv.configure_faults(|f| f.return_404 = true).await;
    let none = engine
        .check_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("no releases must fail");
    assert!(matches!(none, EngineError::NotFound(_)));

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn update_check_and_apply_with_ed25519_tls_proxy_and_faults() {
    let cluster = MockTelegramCluster::start().await;
    let (_tmp, engine, backend) = setup_engine_with_session(
        cluster.build_client_session(),
        &cluster,
        AppConfig::default(),
    )
    .await;

    let http_srv = MockUpdateServer::start(false).await;
    let payload_v9 = b"#!/bin/sh\necho upgraded-v9.9.9\n".to_vec();
    http_srv.set_binary_payload(payload_v9.clone()).await;

    // 1. check_update targets beautifulrem/tdl-next, validates tags, and NEVER leaks GITHUB_TOKEN to TDLN_UPDATE_BASE_URL
    let check = engine
        .check_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                github_token: Some("ghp_must_not_leak".to_string()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect("check_update latest");
    assert!(check.update_available);
    assert_eq!(check.latest_version, "9.9.9");
    assert!(!http_srv.saw_authorization_header(), "GITHUB_TOKEN leaked!");
    let paths = http_srv.requested_paths().await;
    assert!(paths.contains(&"/repos/beautifulrem/tdl-next/releases/latest".to_string()));

    let tag_check = engine
        .check_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                target_version: Some("9.9.9".to_string()),
                current_version: Some("v9.9.9".to_string()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect("check_update tag");
    assert!(!tag_check.update_available);
    assert!(
        http_srv
            .requested_paths()
            .await
            .contains(&"/repos/beautifulrem/tdl-next/releases/tags/v9.9.9".to_string())
    );

    let bad_tag = engine
        .check_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                target_version: Some("../evil".to_string()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("path injection tag must fail");
    assert!(matches!(bad_tag, EngineError::InvalidInput(_)));

    // 2. apply_update succeeds on SHA-256 alone when neither key nor signature asset is configured
    let exe_tmp = tempdir().expect("exe tmp");
    let exe_dir = exe_tmp.path().join("bin");
    fs::create_dir_all(&exe_dir).expect("mkdir bin");
    let exe_path = exe_dir.join("tdln");
    let original_bytes = b"original-tdln-binary".to_vec();
    fs::write(&exe_path, &original_bytes).expect("write exe");

    let apply_sha_only = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect("apply sha256 only");
    assert!(apply_sha_only.updated);
    assert!(!apply_sha_only.signature_verified);
    assert_eq!(fs::read(&exe_path).expect("read"), payload_v9);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&exe_path).expect("meta").permissions().mode() & 0o777,
            0o755
        );
    }

    // 3. Ed25519 signature verification (.sig & .asc, Raw32/Base64/SpkiPem) + fail-closed faults
    fs::write(&exe_path, &original_bytes).expect("reset exe");
    // 3a. Fail closed when signing_public_key is set but release has no signature asset
    let missing_sig = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                signing_public_key: Some(UpdatePublicKey::Raw32(http_srv.public_key_bytes())),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("missing sig must fail closed");
    assert!(matches!(missing_sig, EngineError::Integrity(_)));
    assert_eq!(fs::read(&exe_path).expect("unchanged"), original_bytes);

    // 3b. Enable signature + tamper signature -> fails closed
    http_srv
        .configure_faults(|f| {
            f.include_signature = true;
            f.tamper_signature = true;
        })
        .await;
    let bad_sig = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                signing_public_key: Some(UpdatePublicKey::Base64(http_srv.public_key_b64())),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("tampered sig must fail");
    assert!(matches!(bad_sig, EngineError::Integrity(_)));
    assert_eq!(fs::read(&exe_path).expect("unchanged"), original_bytes);

    // 3c. Valid .asc armored signature + SPKI PEM key -> succeeds!
    http_srv
        .configure_faults(|f| {
            f.tamper_signature = false;
            f.use_asc_only = true;
        })
        .await;
    let ok_asc = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                signing_public_key: Some(UpdatePublicKey::SpkiPem(http_srv.public_key_pem())),
                require_signature: true,
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect("valid .asc + SPKI PEM");
    assert!(ok_asc.updated);
    assert!(ok_asc.signature_verified);
    assert_eq!(fs::read(&exe_path).expect("updated"), payload_v9);

    // 4. Tampered archive, tampered checksum, 404, traversal, symlink, unwritable dir, /Cellar/
    fs::write(&exe_path, &original_bytes).expect("reset exe");
    http_srv
        .configure_faults(|f| {
            f.include_signature = false;
            f.use_asc_only = false;
            f.tamper_archive = true;
        })
        .await;
    let err_archive = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("tampered archive");
    assert!(matches!(err_archive, EngineError::Integrity(_)));
    assert_eq!(fs::read(&exe_path).expect("unchanged"), original_bytes);

    http_srv
        .configure_faults(|f| {
            f.tamper_archive = false;
            f.traversal_entry_name = Some("../evil".to_string());
        })
        .await;
    let err_trav = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("traversal entry must fail");
    assert!(matches!(err_trav, EngineError::UnsafePath(_)));

    http_srv
        .configure_faults(|f| {
            f.traversal_entry_name = None;
            f.symlink_entry = true;
        })
        .await;
    let err_sym = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("symlink entry must fail");
    assert!(matches!(err_sym, EngineError::UnsafePath(_)));

    http_srv
        .configure_faults(|f| {
            f.symlink_entry = false;
            f.return_404 = true;
        })
        .await;
    let err_404 = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("404 must fail");
    assert!(matches!(err_404, EngineError::NotFound(_)));
    http_srv.configure_faults(|f| f.return_404 = false).await;

    // Homebrew /Cellar/ guard
    let cellar_exe = exe_tmp.path().join("Cellar/tdl-next/0.1.0/bin/tdln");
    fs::create_dir_all(cellar_exe.parent().expect("parent")).expect("mkdir cellar");
    fs::write(&cellar_exe, b"brew").expect("write cellar");
    let err_cellar = engine
        .apply_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(cellar_exe),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await
        .expect_err("Cellar path rejected");
    assert!(matches!(err_cellar, EngineError::PermissionDenied(_)));

    // Unwritable directory (0o555) -> PermissionDenied without root check
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ro_dir = exe_tmp.path().join("ro_bin");
        fs::create_dir_all(&ro_dir).expect("mkdir ro");
        let ro_exe = ro_dir.join("tdln");
        fs::write(&ro_exe, &original_bytes).expect("write ro_exe");
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).expect("chmod 0555");
        let err_ro = engine
            .apply_update(
                UpdateOptions {
                    base_url: Some(http_srv.base_url().to_string()),
                    current_version: Some("v0.1.0".to_string()),
                    target_executable: Some(ro_exe),
                    ..Default::default()
                },
                &engine.cancel_token(),
            )
            .await;
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).expect("restore perms");
        assert!(
            matches!(err_ro, Err(EngineError::PermissionDenied(_))),
            "expected PermissionDenied on 0o555 dir, got {err_ro:?}"
        );
    }

    // 5. Strict TLS HTTPS MockUpdateServer + TDLN_PROXY_CA + MockHttpsProxy + MockSocks5Proxy
    let https_srv = MockUpdateServer::start(true).await;
    https_srv.set_binary_payload(payload_v9.clone()).await;

    // 5a. Strict TLS rejects self-signed HTTPS server when CA is NOT trusted
    let tls_reject = engine
        .check_update(
            UpdateOptions {
                base_url: Some(https_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                ..Default::default()
            },
            &engine.cancel_token(),
        )
        .await;
    assert!(
        matches!(tls_reject, Err(EngineError::Protocol(_))),
        "strict TLS must reject untrusted self-signed cert: {tls_reject:?}"
    );

    // 5b. With custom CA PEM + MockHttpsProxy -> succeeds!
    let https_proxy = MockHttpsProxy::start().await;
    let combined_ca_path = exe_tmp.path().join("combined_ca.pem");
    let mut combined_pem = https_srv.ca_cert_pem().expect("srv ca").to_vec();
    combined_pem.extend_from_slice(https_proxy.ca_cert_pem());
    fs::write(&combined_ca_path, &combined_pem).expect("write combined CA");

    let proxy_tmp = tempdir().expect("proxy tmp");
    let proxy_data_dir = proxy_tmp.path().join("state");
    let proxy_storage = StorageHandle::open(StorageOptions::in_data_dir(&proxy_data_dir))
        .await
        .expect("storage");
    let proxy_secrets =
        SecretStore::open(&proxy_data_dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
    let mut proxy_app = AppConfig {
        data_dir: proxy_data_dir,
        custom_ca_pem_path: Some(combined_ca_path.clone()),
        proxy: ProxyConfig::HttpConnect {
            host: "127.0.0.1".to_string(),
            port: https_proxy.addr().port(),
            username: None,
            password: None,
            tls: true,
            tls_verify: true,
            custom_ca_pem: Some(combined_pem.clone()),
        },
        ..AppConfig::default()
    };
    proxy_app.sync_proxy_ca().expect("sync ca");
    let proxy_cfg = EngineConfig::from_app_config(proxy_app).expect("proxy cfg");
    let proxy_engine = EngineHandle::open(
        proxy_cfg,
        proxy_storage,
        proxy_secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn MediaPool>,
    )
    .await
    .expect("proxy engine");

    fs::write(&exe_path, &original_bytes).expect("reset exe");
    let via_https_proxy = proxy_engine
        .apply_update(
            UpdateOptions {
                base_url: Some(https_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                target_executable: Some(exe_path.clone()),
                ..Default::default()
            },
            &proxy_engine.cancel_token(),
        )
        .await
        .expect("apply_update via HTTPS proxy + custom CA");
    assert!(via_https_proxy.updated);
    assert!(https_proxy.tunneled_connections() >= 1);
    assert_eq!(fs::read(&exe_path).expect("updated"), payload_v9);
    proxy_engine
        .shutdown()
        .await
        .expect("shutdown proxy engine");

    // 5c. Also test via MockSocks5Proxy!
    let socks_proxy = MockSocks5Proxy::start(None).await;
    let socks_tmp = tempdir().expect("socks tmp");
    let socks_data_dir = socks_tmp.path().join("state");
    let socks_storage = StorageHandle::open(StorageOptions::in_data_dir(&socks_data_dir))
        .await
        .expect("storage");
    let socks_secrets =
        SecretStore::open(&socks_data_dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
    let socks_app = AppConfig {
        data_dir: socks_data_dir,
        proxy: ProxyConfig::Socks5 {
            host: "127.0.0.1".to_string(),
            port: socks_proxy.addr().port(),
            username: None,
            password: None,
            remote_dns: true,
        },
        ..AppConfig::default()
    };
    let socks_cfg = EngineConfig::from_app_config(socks_app).expect("socks cfg");
    let socks_engine = EngineHandle::open(
        socks_cfg,
        socks_storage,
        socks_secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn MediaPool>,
    )
    .await
    .expect("socks engine");

    let via_socks = socks_engine
        .check_update(
            UpdateOptions {
                base_url: Some(http_srv.base_url().to_string()),
                current_version: Some("v0.1.0".to_string()),
                ..Default::default()
            },
            &socks_engine.cancel_token(),
        )
        .await
        .expect("check_update via SOCKS5 proxy");
    assert!(via_socks.update_available);
    assert!(socks_proxy.tunneled_connections() >= 1);
    socks_engine
        .shutdown()
        .await
        .expect("shutdown socks engine");

    // 6. Direct zip extraction safety verification (valid, traversal, symlink)
    let zip_tmp = tempdir().expect("zip tmp");
    let good_zip_path = zip_tmp.path().join("good.zip");
    {
        let mut zw = ZipWriter::new(fs::File::create(&good_zip_path).expect("create"));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zw.start_file("tdln.exe", opts).expect("start");
        zw.write_all(b"windows-pe-payload").expect("write");
        zw.finish().expect("finish");
    }
    let mut out_zip_bin = tempfile::NamedTempFile::new_in(zip_tmp.path()).expect("tmp");
    extract_binary_from_zip(
        &fs::File::open(&good_zip_path).expect("open"),
        "tdln.exe",
        out_zip_bin.as_file_mut(),
    )
    .expect("extract good zip");
    assert_eq!(
        fs::read(out_zip_bin.path()).expect("read"),
        b"windows-pe-payload"
    );

    let sym_zip_path = zip_tmp.path().join("sym.zip");
    {
        let mut zw = ZipWriter::new(fs::File::create(&sym_zip_path).expect("create"));
        let opts = SimpleFileOptions::default();
        zw.add_symlink("evil_sym", "/etc/passwd", opts)
            .expect("add symlink");
        zw.start_file("tdln.exe", opts).expect("start");
        zw.write_all(b"x").expect("write");
        zw.finish().expect("finish");
    }
    let mut dummy_out = tempfile::NamedTempFile::new_in(zip_tmp.path()).expect("tmp");
    let zip_sym_err = extract_binary_from_zip(
        &fs::File::open(&sym_zip_path).expect("open"),
        "tdln.exe",
        dummy_out.as_file_mut(),
    )
    .expect_err("zip symlink rejected");
    assert!(matches!(zip_sym_err, EngineError::UnsafePath(_)));

    let trav_zip_path = zip_tmp.path().join("trav.zip");
    {
        let mut zw = ZipWriter::new(fs::File::create(&trav_zip_path).expect("create"));
        let opts = SimpleFileOptions::default();
        zw.start_file("../evil.exe", opts).expect("start");
        zw.write_all(b"x").expect("write");
        zw.finish().expect("finish");
    }
    let zip_trav_err = extract_binary_from_zip(
        &fs::File::open(&trav_zip_path).expect("open"),
        "tdln.exe",
        dummy_out.as_file_mut(),
    )
    .expect_err("zip traversal rejected");
    assert!(matches!(zip_trav_err, EngineError::UnsafePath(_)));

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
