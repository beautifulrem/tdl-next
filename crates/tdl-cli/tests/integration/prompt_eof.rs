use std::process::Stdio;

use tdl_core::{AppProfile, Namespace};
use tdl_protocol::TdlSession;
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};

use crate::common::tdln_cmd;

#[test]
fn backup_encrypt_closed_stdin_eof_exits_usage_2() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out_file = tmp.path().join("out.tdln.enc");

    let output = tdln_cmd()
        .args(["backup", "--encrypt", "-d"])
        .arg(&out_file)
        .env("HOME", tmp.path())
        .env("TDLN_DATA_DIR", tmp.path().join("data"))
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn tdln backup --encrypt");

    assert_eq!(
        output.status.code(),
        Some(2),
        "expected exit code 2 on password EOF, got {:?}, stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    assert!(
        stderr.contains("eof"),
        "expected EOF message in stderr: {stderr}"
    );
    assert!(!out_file.exists(), "backup file must not be created on EOF");
}

#[tokio::test]
async fn dl_rejects_userinfo_and_port_in_telegram_url_with_exit_2() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("data");

    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");
    let session = TdlSession::new(1);
    session.set_auth_key(1, [0x42u8; 256]);
    session.set_dc_endpoint(
        1,
        "127.0.0.1:10443".parse().expect("addr"),
        None,
        false,
        false,
    );
    storage
        .save_session_split_with_proxy(
            &secrets,
            &Namespace::default(),
            &AppProfile::builtin(),
            (Some(1001), None),
            &session.export_snapshot(),
            1_700_000_000,
        )
        .await
        .expect("seed session");
    storage.shutdown().await.expect("shutdown storage");

    for bad_url in [
        "https://user:pass@t.me:8443/durov/42",
        "https://t.me:443/c/12345/67",
        "https://user@telegram.me/s/durov/42",
    ] {
        let output = tdln_cmd()
            .args(["dl", "-u", bad_url, "-d"])
            .arg(tmp.path().join("dl"))
            .env("HOME", tmp.path())
            .env("TDLN_DATA_DIR", &data_dir)
            .env("DBUS_SESSION_BUS_ADDRESS", "")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("spawn tdln dl");

        assert_eq!(
            output.status.code(),
            Some(2),
            "expected exit code 2 for {bad_url}, got {:?}, stderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
