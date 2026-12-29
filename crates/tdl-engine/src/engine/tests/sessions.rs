use super::*;

pub(super) fn test_auth(user_id: i64) -> tdl_protocol::AuthOutcome {
    tdl_protocol::AuthOutcome {
        user_id,
        username: None,
        first_name: None,
        last_name: None,
        is_bot: false,
    }
}

fn desktop_bundle(
    ns: &Namespace,
    user_id: i64,
    snapshot: &tdl_protocol::SessionSnapshot,
) -> tdl_storage::NamespaceBackupBundle {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    let dc_auth_keys_b64 = snapshot
        .dc_options
        .iter()
        .filter_map(|dc| {
            let key = tdl_protocol::decode_hex_256(dc.auth_key_hex.as_deref()?)?;
            Some((dc.id, STANDARD.encode(&key[..])))
        })
        .collect();
    let dc_endpoints = snapshot
        .dc_options
        .iter()
        .map(|dc| tdl_storage::DcEndpointRecord {
            dc_id: dc.id,
            ipv4: dc.ipv4.to_string(),
            ipv6: dc.ipv6.to_string(),
            media_only_addr: None,
            cdn_addr: None,
        })
        .collect();
    tdl_storage::NamespaceBackupBundle {
        version: tdl_storage::BACKUP_BUNDLE_VERSION,
        namespaces: std::collections::BTreeMap::from([(
            ns.to_string(),
            tdl_storage::NamespaceBackupEntry {
                app_kind: "desktop".to_string(),
                api_id: Some(tdl_core::AppProfile::desktop().api_id()),
                app_hash: None,
                proxy_password: None,
                home_dc: snapshot.home_dc,
                user_id: Some(user_id),
                username: None,
                first_name: None,
                last_name: None,
                is_bot: false,
                dc_auth_keys_b64,
                dc_endpoints,
                updates_state: Some(snapshot.updates_state.clone()),
                peers: snapshot
                    .peers
                    .iter()
                    .map(tdl_storage::CachedPeerRecord::from)
                    .collect(),
            },
        )]),
    }
}

#[tokio::test]
async fn waiting_dialog_query_rechecks_the_session_before_retrying() {
    struct FloodOnce(std::sync::atomic::AtomicUsize);

    #[tdl_protocol::async_trait]
    impl tdl_testkit::InMemHooks for FloodOnce {
        async fn on_list_dialogs(
            &self,
        ) -> Option<Result<Vec<tdl_protocol::DialogSummary>, tdl_protocol::ProtocolError>> {
            if self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed) > 0 {
                return Some(Ok(Vec::new()));
            }
            Some(Err(tdl_protocol::ProtocolError::FloodWait {
                seconds: 1,
                premium: false,
            }))
        }
    }

    let tmp = tempdir().expect("tempdir");
    let calls = Arc::new(FloodOnce(0.into()));
    let backend = InMemBackend::with_hooks(1, calls.clone());
    let engine = open_in_mem_engine_with(tmp.path(), AppConfig::default(), backend).await;
    let ns = Namespace::default();
    let store = engine.storage();
    engine.bind_session(
        None,
        store.session_revision(&ns).await.expect("original session"),
    );
    let cluster = MockTelegramCluster::start().await;
    let cancel = engine.cancel_token();
    let mut events = engine.subscribe();
    let dialogs = engine.list_dialogs(&cancel);
    tokio::pin!(dialogs);
    tokio::select! {
        event = events.recv() => assert!(matches!(event.expect("cooldown"), crate::EngineEvent::RateLimitWait { dc_id: Some(1), .. })),
        result = &mut dialogs => panic!("expected a flood wait, got {result:?}"),
    }
    store
        .save_new_login(
            engine.secrets(),
            &ns,
            &tdl_core::AppProfile::builtin(),
            (test_auth(1001), None),
            &cluster.build_client_session().export_snapshot(),
            100,
        )
        .await
        .expect("external login");
    let err = dialogs.await.expect_err("the session changed");
    assert!(matches!(err, EngineError::InvalidInput(_)), "{err}");
    assert_eq!(calls.0.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[tokio::test]
async fn session_checks_wait_for_the_local_login_binding() {
    let tmp = tempdir().expect("tempdir");
    let engine = open_in_mem_engine(tmp.path(), AppConfig::default()).await;
    let ns = Namespace::default();
    let store = engine.storage();
    engine.bind_session(None, store.session_revision(&ns).await.expect("signed out"));
    let cluster = MockTelegramCluster::start().await;
    let commit = engine.begin_login_commit().await;
    store
        .save_new_login(
            engine.secrets(),
            &ns,
            &tdl_core::AppProfile::builtin(),
            (test_auth(1001), None),
            &cluster.build_client_session().export_snapshot(),
            100,
        )
        .await
        .expect("save local login");
    let revision = store.session_revision(&ns).await.expect("signed in");
    let mut check = Box::pin(engine.ensure_current_session());
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut check)
            .await
            .is_err(),
        "a check saw the committed login before the backend was bound"
    );
    engine.bind_session(Some(1001), revision);
    drop(commit);
    check.await.expect("same backend");
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn transfer_previews_reject_session_replacement_during_peer_resolution() {
    use crate::{DownloadOptions, ForwardOptions, UploadOptions};
    use tdl_protocol::{LinkTarget, PeerIdKind, PeerRefData, ProtocolError, SessionSnapshot};

    struct ReplaceSession {
        store: StorageHandle,
        secrets: SecretStore,
        snapshot: SessionSnapshot,
    }

    #[async_trait::async_trait]
    impl tdl_testkit::InMemHooks for ReplaceSession {
        async fn on_resolve_peer(
            &self,
            _target: &LinkTarget,
        ) -> Option<Result<PeerRefData, ProtocolError>> {
            let bundle = desktop_bundle(&Namespace::default(), 1001, &self.snapshot);
            tdl_storage::BackupManager::import_bundle(&self.store, &self.secrets, &bundle, 100)
                .await
                .expect("replace session while resolving");
            None
        }
    }

    let tmp = tempdir().expect("tempdir");
    let dir = tmp.path().join("state");
    let cluster = MockTelegramCluster::start().await;
    let other = StorageHandle::open_in_dir(&dir)
        .await
        .expect("second process");
    let hook = Arc::new(ReplaceSession {
        store: other.clone(),
        secrets: SecretStore::open(&dir, SecretBackendMode::EncryptedFileOnly).expect("secrets"),
        snapshot: cluster.build_client_session().export_snapshot(),
    });
    let mut backend = InMemBackend::with_hooks(1, hook);
    let peer = PeerRefData {
        id: 42,
        kind: PeerIdKind::Channel,
        access_hash: Some(555),
    };
    backend.seed_message(peer, 7, 1, 4096, "file.bin");
    let engine = open_in_mem_engine_with(&dir, AppConfig::default(), backend).await;
    let source = tmp.path().join("file.bin");
    std::fs::write(&source, b"preview").expect("source");
    let output = tmp.path().join("downloads");
    let ns = Namespace::default();
    for action in ["download", "upload", "forward"] {
        let revision = other.session_revision(&ns).await.expect("revision");
        engine.bind_session(Some(1001), revision);
        let links = vec!["https://t.me/c/42/7".into()];
        let cancel = engine.cancel_token();
        let result = match action {
            "download" => engine
                .preview_download(
                    DownloadOptions {
                        dir: output.clone(),
                        sources: links,
                        ..Default::default()
                    },
                    cancel,
                )
                .await
                .map(drop),
            "upload" => engine
                .preview_upload(
                    UploadOptions {
                        paths: vec![source.clone()],
                        chat: Some("target".into()),
                        remove: true,
                        ..Default::default()
                    },
                    cancel,
                )
                .await
                .map(drop),
            _ => engine
                .submit_forward(
                    ForwardOptions {
                        from: links,
                        to: Some("target".into()),
                        dry_run: true,
                        ..Default::default()
                    },
                    cancel,
                )
                .await
                .map(drop),
        };
        assert!(
            matches!(&result, Err(EngineError::InvalidInput(reason)) if reason.contains("changed")),
            "{action}: {result:?}"
        );
    }
    assert!(!output.exists());
    assert!(source.is_file());
    assert!(
        other
            .list_tasks(None, None)
            .await
            .expect("tasks")
            .is_empty()
    );
    engine.shutdown().await.expect("shutdown");
    other.shutdown().await.expect("second process exit");
}

#[tokio::test]
async fn bound_session_cannot_use_another_namespaces_upload_receipt() {
    use crate::{DownloadOptions, ForwardOptions, UploadOptions};

    let tmp = tempdir().expect("tempdir");
    let work = Namespace::new("work").expect("namespace");
    let engine = open_in_mem_engine(
        &tmp.path().join("state"),
        AppConfig {
            namespace: work.clone(),
            ..Default::default()
        },
    )
    .await;
    let source = tmp.path().join("source.bin");
    std::fs::write(&source, b"selected account").expect("source");
    let mut opts = UploadOptions {
        paths: vec![source.clone()],
        chat: Some("target".into()),
        ..Default::default()
    };
    // Injected engines can serve multiple namespaces until bound to a login.
    let prior = engine
        .submit_upload(opts.clone(), engine.cancel_token())
        .await
        .expect("default receipt");
    assert_eq!(prior.uploaded.len(), 1);
    let revision = engine
        .storage()
        .session_revision(&work)
        .await
        .expect("revision");
    engine.bind_session(Some(1234), revision);
    opts.remove = true;
    let result = engine
        .submit_upload(opts.clone(), engine.cancel_token())
        .await;
    assert!(
        matches!(&result, Err(EngineError::InvalidInput(reason)) if reason.contains("namespace")),
        "{result:?}"
    );
    assert!(source.is_file());
    assert!(
        engine
            .preview_upload(opts, engine.cancel_token())
            .await
            .is_err()
    );
    let download = DownloadOptions::default();
    assert!(matches!(
        engine.preview_download(download, engine.cancel_token()).await,
        Err(EngineError::InvalidInput(reason)) if reason.contains("namespace")
    ));
    assert!(matches!(
        engine.submit_forward(ForwardOptions { dry_run: true, ..Default::default() }, engine.cancel_token()).await,
        Err(EngineError::InvalidInput(reason)) if reason.contains("namespace")
    ));
    let mut foreign = TransferTask::new(Namespace::default(), TransferKind::Download, 4096, 10);
    foreign.state = TransferState::Paused;
    engine
        .storage()
        .upsert_task(&foreign)
        .await
        .expect("foreign task");
    assert!(engine.get_task(foreign.id).await.is_err());
    assert!(engine.cancel_task(foreign.id).await.is_err());
    assert_eq!(
        engine.storage().get_task(foreign.id).await.expect("read"),
        Some(foreign)
    );
    assert!(
        engine
            .storage()
            .list_tasks(Some(&work), None)
            .await
            .expect("tasks")
            .is_empty()
    );
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn profile_recovery_is_local_and_rechecks_credentials_at_purge() {
    struct LocalOnly;

    #[tdl_protocol::async_trait]
    impl tdl_testkit::InMemHooks for LocalOnly {
        async fn on_log_out(&self) -> Option<Result<(), tdl_protocol::ProtocolError>> {
            panic!("clearing a local profile must never revoke a Telegram session");
        }
    }

    for restored in [false, true] {
        let tmp = tempdir().expect("tempdir");
        let backend = InMemBackend::with_hooks(1, Arc::new(LocalOnly));
        let engine = open_in_mem_engine_with(tmp.path(), AppConfig::default(), backend).await;
        let ns = Namespace::default();
        let store = engine.storage();
        let mut profile = tdl_storage::NamespaceRecord::new(ns.clone(), "builtin", None, 2, 1);
        profile.user_id = Some(42);
        store
            .upsert_namespace_profile(profile)
            .await
            .expect("profile");
        let revision = store.session_revision(&ns).await.expect("revision");

        {
            use crate::transfer_lock::{
                ExclusiveTransferLock, account_lock_path, try_exclusive_transfer_lock,
            };
            let lock = account_lock_path(store, engine.config(), &ns);
            let ExclusiveTransferLock::Acquired(Some(_guard)) = try_exclusive_transfer_lock(lock)
                .await
                .expect("account lock")
            else {
                panic!("expected a disk-backed account lock");
            };
            assert!(
                engine
                    .try_clear_empty_profile_if_current(&revision)
                    .await
                    .expect("lock contention")
                    .is_none()
            );
            assert!(store.get_namespace(&ns).await.expect("profile").is_some());
        }
        let token = engine
            .secrets()
            .load_or_create_serve_token(&ns)
            .expect("serve token");
        if restored {
            // The store becomes readable after confirmation, with no SQLite change.
            engine
                .secrets()
                .store_account(&tdl_storage::AccountCredentials {
                    namespace: ns.clone(),
                    user_id: Some(42),
                    app_id: 1,
                    app_hash: zeroize::Zeroizing::new("hash".into()),
                    app_kind: "builtin".into(),
                    dc_auth_keys: [(2, zeroize::Zeroizing::new([7u8; 256]))].into(),
                    proxy_password: None,
                })
                .expect("restore credentials");
        }
        let outcome = engine.try_clear_empty_profile_if_current(&revision).await;
        if restored {
            outcome.expect_err("preserve restored account");
            assert!(store.get_namespace(&ns).await.expect("profile").is_some());
            assert_eq!(
                engine
                    .secrets()
                    .load_account(&ns)
                    .expect("credentials")
                    .user_id,
                Some(42)
            );
        } else {
            let summary = outcome.expect("clear local profile").expect("unlocked");
            assert!(!summary.remote_logged_out);
            assert!(summary.local_purged);
            assert!(store.get_namespace(&ns).await.expect("profile").is_none());
        }
        assert_eq!(
            engine
                .secrets()
                .load_serve_token(&ns)
                .expect("preserve serve token"),
            token
        );
        engine.shutdown().await.expect("shutdown");
    }
}
