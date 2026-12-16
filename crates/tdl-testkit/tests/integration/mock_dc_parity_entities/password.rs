use super::*;

#[tokio::test]
async fn check_password_accepts_non_empty_srp_when_password_none_and_arbitrary_auth_key() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .configure_auth(|cfg| {
            cfg.require_2fa = true;
            cfg.srp_password = None;
        })
        .await;

    let session = cluster.build_unauthed_client_session();
    let backend = GrammersBackend::connect(
        Arc::clone(&session),
        cluster.backend_config(BackendConfig::default()),
    )
    .await
    .expect("connect");

    let tok = backend
        .request_login_code("10000000001", "hash")
        .await
        .expect("send code");
    let err = backend
        .sign_in_code(&tok, "12345")
        .await
        .expect_err("expected 2FA");
    assert!(matches!(err, ProtocolError::PasswordRequired));

    let challenge = backend.password_challenge().await.expect("getPassword");
    let auth = backend
        .check_password(&challenge, b"any-secret-2fa")
        .await
        .expect("checkPassword when srp_password is None");
    assert_eq!(auth.user_id, 42_001);

    // Register arbitrary auth key and verify server accepts encrypted packets with it.
    let raw_key = [0x3du8; 256];
    let kid = cluster.register_auth_key(raw_key, Some(1), true).await;
    let ak = AuthKey::from_bytes(raw_key);
    assert_eq!(i64::from_le_bytes(ak.key_id()), kid);

    // Verify plain_packet roundtrip helpers work
    let plain = encode_plain_packet(1, b"hello");
    let (mid, body) = decode_plain_packet(&plain).expect("decode plain");
    assert_eq!(mid, 1);
    assert_eq!(body, b"hello");

    backend.shutdown().await;
}

#[tokio::test]
async fn check_password_refreshes_challenge_once_on_srp_id_invalid_or_password_changed() {
    for error_name in ["SRP_ID_INVALID", "SRP_PASSWORD_CHANGED"] {
        let cluster = MockTelegramCluster::start().await;
        cluster
            .configure_auth(|cfg| {
                cfg.require_2fa = true;
                cfg.srp_password = Some(b"valid-2fa".to_vec());
            })
            .await;

        let session = cluster.build_unauthed_client_session();
        let backend = GrammersBackend::connect(
            Arc::clone(&session),
            cluster.backend_config(BackendConfig::default()),
        )
        .await
        .expect("connect");

        let tok = backend
            .request_login_code("10000000002", "hash")
            .await
            .expect("send code");
        assert!(matches!(
            backend.sign_in_code(&tok, "12345").await,
            Err(ProtocolError::PasswordRequired)
        ));

        let challenge = backend.password_challenge().await.expect("getPassword");
        cluster
            .faults
            .update(|f| {
                f.generic_rules.push(GenericFaultRule {
                    code: 400,
                    message: error_name.to_string(),
                    ..GenericFaultRule::new("auth.checkPassword", GenericFaultAction::RpcError)
                });
            })
            .await;

        let auth = backend
            .check_password(&challenge, b"valid-2fa")
            .await
            .unwrap_or_else(|e| {
                panic!("check_password should refresh challenge on {error_name}: {e}")
            });
        assert_eq!(auth.user_id, 42_001);

        let log = cluster.audit_log().await;
        let get_pwd_count = log
            .iter()
            .filter(|e| e.rpc_name == "account.getPassword")
            .count();
        let check_pwd_count = log
            .iter()
            .filter(|e| e.rpc_name == "auth.checkPassword")
            .count();
        assert_eq!(get_pwd_count, 2, "{error_name}: expected initial + refresh");
        assert_eq!(check_pwd_count, 2, "{error_name}: expected initial + retry");

        backend.shutdown().await;
    }
}
