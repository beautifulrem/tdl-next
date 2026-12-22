use super::*;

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
        .save_session_split_with_proxy(
            engine.secrets(),
            &ns,
            &tdl_core::AppProfile::builtin(),
            (Some(1001), None),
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
        .save_session_split_with_proxy(
            engine.secrets(),
            &ns,
            &tdl_core::AppProfile::builtin(),
            (Some(1001), None),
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
async fn checked_upload_rechecks_the_account_after_waiting_for_transfer_locks() {
    use crate::transfer_lock::{
        ExclusiveTransferLock, account_lock_path, transfer_lock_path, try_exclusive_transfer_lock,
    };
    let tmp = tempdir().expect("tempdir");
    let engine = open_in_mem_engine(tmp.path(), AppConfig::default()).await;
    let ns = Namespace::default();
    let revision = engine
        .storage()
        .session_revision(&ns)
        .await
        .expect("revision");
    engine.bind_session(Some(1001), revision.clone());
    let path = tmp.path().join("input.bin");
    std::fs::write(&path, b"input").expect("write");
    let mut opts = crate::UploadOptions {
        paths: vec![path],
        chat: Some("target".into()),
        fingerprint_preview: true,
        ..Default::default()
    };
    let (_, preview) = engine
        .preview_upload(opts.clone(), engine.cancel_token())
        .await
        .expect("plan");
    opts.expected_plan = Some(preview.plan.expect("saved plan"));
    let guard =
        try_exclusive_transfer_lock(account_lock_path(engine.storage(), engine.config(), &ns))
            .await
            .expect("lock");
    assert!(matches!(guard, ExclusiveTransferLock::Acquired(Some(_))));
    let run = engine.submit_upload(opts, engine.cancel_token());
    tokio::pin!(run);
    // The global lock precedes the account lock and follows plan comparison.
    let global = transfer_lock_path(engine.storage(), engine.config());
    let wait = async {
        while !matches!(
            try_exclusive_transfer_lock(global.clone())
                .await
                .expect("check"),
            ExclusiveTransferLock::Contended
        ) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        result = &mut run => panic!("expected account lock contention: {result:?}"),
        ready = tokio::time::timeout(Duration::from_secs(5), wait) => ready.expect("preflight"),
    }
    engine.bind_session(Some(1002), revision);
    drop(guard);
    let err = run.await.expect_err("different account");
    assert!(matches!(
        err,
        EngineError::PlanChanged {
            phase: "preflight",
            ..
        }
    ));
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
            self.store
                .save_session_split_with_proxy(
                    &self.secrets,
                    &Namespace::default(),
                    &tdl_core::AppProfile::desktop(),
                    (Some(1001), None),
                    &self.snapshot,
                    100,
                )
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
