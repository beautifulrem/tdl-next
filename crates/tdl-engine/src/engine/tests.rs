use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tdl_core::{
    AppConfig, MediaDescriptor, Namespace, OriginRef, TransferId, TransferKind, TransferState,
    TransferTask,
};
use tdl_protocol::{FileLocation, MediaPool, MtprotoBackend};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::{InMemBackend, MockTelegramCluster};
use tempfile::tempdir;

use crate::{EngineConfig, EngineError, EngineHandle, KernelDownloadRequest};

async fn open_in_mem_engine(data_dir: &Path, app: AppConfig) -> EngineHandle {
    open_in_mem_engine_with(data_dir, app, InMemBackend::new(1)).await
}

async fn open_in_mem_engine_with(
    data_dir: &Path,
    app: AppConfig,
    backend: InMemBackend,
) -> EngineHandle {
    let storage = StorageHandle::open(StorageOptions::in_data_dir(data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: data_dir.to_path_buf(),
        ..app
    })
    .expect("engine config");
    let mock = Arc::new(backend);
    EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&mock) as Arc<dyn MtprotoBackend>,
        mock as Arc<dyn MediaPool>,
    )
    .await
    .expect("open engine")
}

fn download_req(
    task_id: TransferId,
    base_dir: PathBuf,
    file_name: &str,
    size: u64,
    loc: FileLocation,
) -> KernelDownloadRequest {
    KernelDownloadRequest {
        task_id: Some(task_id),
        namespace: Namespace::default(),
        media: MediaDescriptor {
            file_name: Some(file_name.to_string()),
            mime_type: Some("application/octet-stream".to_string()),
            size: Some(size),
            location: loc,
            origin: OriginRef::Unknown,
        },
        base_dir,
        relative_path: PathBuf::from(file_name),
        create_base_dir: true,
        overwrite: true,
        restart: false,
        pause_on_cancel: false,
        takeout: None,
    }
}

async fn wait_until(mut cond: impl FnMut() -> bool, what: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !cond() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

#[tokio::test]
async fn exhausted_rpc_retries_preserve_the_final_shared_cooldown() {
    use crate::services::retry_on_flood_and_slowmode_raw;
    use tdl_protocol::{PeerIdKind, PeerRefData, ProtocolError};

    async fn check(slowmode: bool) {
        let tmp = tempdir().expect("tempdir");
        let engine = open_in_mem_engine(tmp.path(), AppConfig::default()).await;
        let peer = PeerRefData {
            kind: PeerIdKind::Channel,
            id: 42,
            access_hash: Some(10),
        };
        let cancel = engine.cancel_token();
        let mut attempts = 0;
        let op = || {
            attempts += 1;
            let seconds = if attempts > engine.config().max_chunk_retries.max(3) {
                60
            } else {
                1
            };
            std::future::ready(Err::<(), _>(if slowmode {
                ProtocolError::SlowmodeWait { seconds }
            } else {
                ProtocolError::FloodWait {
                    seconds,
                    premium: false,
                }
            }))
        };
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            retry_on_flood_and_slowmode_raw(&engine, &peer, &cancel, op),
        )
        .await
        .expect("do not sleep on the last failure")
        .expect("retry result");
        assert!(result.is_err());
        let entries = engine.pool_metrics().await.active_cooldowns;
        assert!(
            entries.iter().any(|e| e.remaining_seconds > 1
                && if slowmode {
                    e.peer_id == Some(peer.id)
                } else {
                    e.dc_id == Some(engine.backend().home_dc())
                }),
            "slowmode={slowmode}, cooldowns={entries:?}"
        );
        engine.shutdown().await.expect("shutdown");
    }
    tokio::join!(check(false), check(true));
}

#[tokio::test]
async fn sending_rechecks_dc_limits_after_waiting_for_a_chat() {
    use crate::{EngineEvent, services::retry_on_flood_and_slowmode};
    use tdl_protocol::{PeerIdKind, PeerRefData};
    let tmp = tempdir().expect("tempdir");
    let engine = open_in_mem_engine(tmp.path(), AppConfig::default()).await;
    let peer = PeerRefData {
        kind: PeerIdKind::Channel,
        id: 42,
        access_hash: Some(10),
    };
    let dc = engine.backend().home_dc();
    engine.pool().cooldowns().record_slowmode(&peer, 1);
    let mut events = engine.subscribe();
    let cancel = engine.cancel_token();
    let mut send = Box::pin(retry_on_flood_and_slowmode(&engine, &peer, &cancel, || {
        std::future::ready(Ok(()))
    }));
    let waits = async {
        assert!(matches!(
            events.recv().await,
            Ok(EngineEvent::RateLimitWait {
                peer_id: Some(42),
                ..
            })
        ));
        engine.pool().cooldowns().record_dc_flood(dc, 60, false);
        assert!(
            matches!(events.recv().await, Ok(EngineEvent::RateLimitWait {dc_id: Some(id), ..}) if id == dc)
        );
    };
    tokio::select! {
        res = &mut send => panic!("request bypassed DC wait: {res:?}"),
        res = tokio::time::timeout(Duration::from_secs(5), waits) => res.expect("both cooldowns"),
    }
    cancel.cancel();
    assert!(matches!(send.await, Err(EngineError::Canceled)));
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn engine_shutdown_keeps_independent_storage_handles_usable() {
    let tmp = tempdir().expect("tempdir");
    let engine = open_in_mem_engine(tmp.path(), AppConfig::default()).await;
    let storage = engine.storage().clone();
    engine.shutdown().await.expect("engine shutdown");
    storage
        .save_app_metadata("owned-by-caller", "ok", 42)
        .await
        .expect("writer still available");
    assert_eq!(
        storage
            .get_app_metadata("owned-by-caller")
            .await
            .expect("reader still available")
            .as_deref(),
        Some("ok")
    );
    storage.shutdown().await.expect("explicit storage shutdown");
}

#[tokio::test]
async fn stopped_engine_does_not_reopen_takeout() {
    let tmp = tempdir().expect("tempdir");
    let engine = open_in_mem_engine(tmp.path(), AppConfig::default()).await;
    engine.clone().shutdown().await.expect("shutdown");
    let result = engine
        .acquire_takeout(Default::default(), &crate::CancelToken::new())
        .await;
    assert!(matches!(result, Err(EngineError::Canceled)), "{result:?}");
}

#[tokio::test]
async fn stopped_engine_disables_existing_range_readers() {
    let tmp = tempdir().expect("tempdir");
    let backend = InMemBackend::new(4096);
    let location = backend.doc_location(19);
    let engine = open_in_mem_engine_with(tmp.path(), AppConfig::default(), backend).await;
    let reader = engine.open_serve_reader_with_options(
        crate::ServeMediaEntry {
            dialog_id: 2001,
            message_id: 19,
            file_name: "test.bin".into(),
            mime_type: "application/octet-stream".into(),
            total_size: 4096,
            mtime: None,
            media: MediaDescriptor {
                file_name: Some("test.bin".into()),
                mime_type: None,
                size: Some(4096),
                location,
                origin: OriginRef::Unknown,
            },
        },
        None,
    );
    let caller = crate::CancelToken::new();
    assert_eq!(
        reader.read_range(0, 4, &caller).await.expect("read").len(),
        4
    );
    engine.shutdown().await.expect("shutdown");
    let result = reader.read_range(4, 4, &caller).await;
    assert!(matches!(result, Err(EngineError::Canceled)), "{result:?}");
    assert!(!caller.is_cancelled());
}

#[tokio::test]
async fn stopped_engine_cannot_purge_a_saved_account() {
    let tmp = tempdir().expect("tempdir");
    let engine = open_in_mem_engine(tmp.path(), AppConfig::default()).await;
    let ns = Namespace::default();
    let cluster = MockTelegramCluster::start().await;
    let store = engine.storage();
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
        .expect("save session");
    let revision = store.session_revision(&ns).await.expect("saved revision");
    engine.clone().shutdown().await.expect("shutdown");
    let res = engine.logout_if_current(None, &revision).await;
    assert!(store.get_namespace(&ns).await.expect("lookup").is_some());
    assert!(matches!(res, Err(EngineError::Canceled)), "{res:?}");
    assert!(matches!(
        engine.logout(None).await,
        Err(EngineError::Canceled)
    ));
    assert_eq!(
        engine
            .secrets()
            .load_account(&ns)
            .expect("saved account")
            .user_id,
        Some(1001)
    );
}

#[tokio::test]
async fn canceled_upload_stops_waiting_for_removal_recovery() {
    let tmp = tempdir().expect("tempdir");
    let engine = open_in_mem_engine(tmp.path(), AppConfig::default()).await;
    let lock = tdl_storage::open_secure_rw(&tmp.path().join("upload-rm.lock")).expect("lock file");
    lock.try_lock().expect("hold recovery lock");
    let source = tmp.path().join("source.bin");
    std::fs::write(&source, b"test").expect("source");
    let opts = crate::UploadOptions {
        paths: vec![source.clone()],
        chat: Some("bench".into()),
        ..Default::default()
    };
    let cancel = engine.cancel_token();
    // Poll the service through its first lock attempt before canceling.
    let mut upload = Box::pin(crate::services::up::submit_upload(
        &engine,
        opts,
        cancel.clone(),
        None,
    ));
    tokio::select! {
        biased;
        result = &mut upload => panic!("upload bypassed recovery lock: {result:?}"),
        () = std::future::ready(()) => {}
    }
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), upload)
        .await
        .expect("cancel must wake the waiter while the lock is held");
    assert!(matches!(result, Err(EngineError::Canceled)), "{result:?}");
    assert_eq!(std::fs::read(source).expect("source"), b"test");
    drop(lock);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn canceled_runner_reports_a_failed_state_write() {
    let tmp = tempdir().expect("tempdir");
    let engine = open_in_mem_engine(tmp.path(), AppConfig::default()).await;
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    task.state = TransferState::Running;
    engine.storage().upsert_task(&task).await.expect("seed");
    let mut events = engine.subscribe();
    let claim = super::ClaimTracker::default();
    claim.mark_active();
    engine
        .storage()
        .clone()
        .shutdown()
        .await
        .expect("stop writer");
    for pause in [true, false] {
        let err = engine
            .inner
            .kernel
            .handle_transfer_cancel::<()>(&mut task, pause, &claim)
            .await
            .expect_err("writer unavailable");
        assert!(matches!(err, EngineError::Storage(_)), "{err:?}");
        assert_eq!(claim.phase(), super::ClaimPhase::Active);
        assert!(matches!(events.try_recv(), Ok(crate::EngineEvent::Error {
            task_id: Some(id), retryable: false, ..
        }) if id == task.id));
    }
}

#[tokio::test]
async fn resume_rejects_stale_clone_staging() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let engine = open_in_mem_engine(&data_dir, AppConfig::default()).await;

    // Clone forwards stage under data_dir/staging/clone_*; those temp dirs must never be
    // resurrected as resumable downloads, and resuming must not even create the dir.
    let base_dir = data_dir.join("staging").join("clone_123456");
    let loc = FileLocation::Document {
        dc_id: 1,
        id: 9114,
        access_hash: 1,
        file_reference: vec![1],
        thumb_size: None,
    };
    let mut req = download_req(TransferId::new(), base_dir.clone(), "clone.bin", 1024, loc);
    req.create_base_dir = true;
    let err = engine
        .resume_download(req, engine.cancel_token())
        .await
        .expect_err("clone staging dir must not be resumable");
    assert!(
        matches!(&err, EngineError::InvalidInput(msg) if msg.contains("tdln fwd")),
        "unexpected error: {err:?}"
    );
    assert!(!base_dir.exists(), "clone staging dir must not be created");
    engine.shutdown().await.expect("shutdown");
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

#[tokio::test]
async fn unclaimed_transfer_cancel_does_not_mutate_foreign_or_active_tasks() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let engine = open_in_mem_engine(&data_dir, AppConfig::default()).await;
    let payload = MockTelegramCluster::deterministic_bytes(64 * 1024, 0xA9);
    let loc = FileLocation::Document {
        dc_id: 1,
        id: 9114,
        access_hash: 1,
        file_reference: vec![1, 2, 3],
        thumb_size: None,
    };

    let dl_dir = tmp.path().join("unclaimed_dl");
    std::fs::create_dir_all(&dl_dir).expect("mkdir");

    // Hold an exclusive transfer lock so `run_download` registers in `active_tasks`
    // and deterministically blocks BEFORE `init_or_resume_download_task` claims the row.
    let lock_path = engine
        .storage()
        .db_path()
        .with_file_name("tdln.transfer.lock");
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open lock file");
    lock_file.try_lock().expect("acquire exclusive lock");

    // 1. Persisted active (`Running`) row with live `.part` (e.g. another process).
    let active_id = TransferId::new();
    let active_paths =
        crate::resolve_download_paths(&dl_dir, Path::new("active.bin"), active_id, true)
            .expect("active paths");
    std::fs::write(active_paths.part_path.as_path(), &payload[..4096]).expect("write active part");
    let mut active_task = TransferTask::new(
        Namespace::default(),
        TransferKind::Download,
        payload.len() as u64,
        100,
    );
    active_task.id = active_id;
    active_task.state = TransferState::Running;
    active_task.destination = Some(active_paths.final_path.as_path().to_path_buf());
    active_task.staging_path = Some(active_paths.part_path.as_path().to_path_buf());
    engine
        .storage()
        .upsert_task(&active_task)
        .await
        .expect("seed active");

    // 1a. Caller cancel token firing before claim must leave row Running and `.part` intact.
    let c1 = engine.cancel_token().child_token();
    let req1 = download_req(
        active_id,
        dl_dir.clone(),
        "active.bin",
        payload.len() as u64,
        loc.clone(),
    );
    let h1 = tokio::spawn({
        let eng = engine.clone();
        let tok = c1.clone();
        async move { eng.run_download(req1, tok).await }
    });
    wait_until(
        || engine.is_task_active_in_process(active_id),
        "h1 active_tasks registration",
    )
    .await;
    c1.cancel();
    assert!(matches!(
        h1.await.expect("join1"),
        Err(EngineError::Canceled)
    ));
    assert_eq!(
        engine
            .get_task(active_id)
            .await
            .expect("get1")
            .expect("row1")
            .state,
        TransferState::Running
    );
    assert!(active_paths.part_path.as_path().exists());

    // 1b. Concurrent `cancel_task(active_id)` setting `force_cancel_terminal` before claim
    //     must ALSO refuse to cancel the persisted active row or unlink its `.part`.
    let req2 = download_req(
        active_id,
        dl_dir.clone(),
        "active.bin",
        payload.len() as u64,
        loc.clone(),
    );
    let h2 = tokio::spawn({
        let eng = engine.clone();
        async move { eng.run_download(req2, eng.cancel_token()).await }
    });
    wait_until(
        || engine.is_task_active_in_process(active_id),
        "h2 active_tasks registration",
    )
    .await;
    engine
        .cancel_task(active_id)
        .await
        .expect("cancel_task returns Ok when signaling registered runner");
    assert!(matches!(
        h2.await.expect("join2"),
        Err(EngineError::Canceled)
    ));
    assert_eq!(
        engine
            .get_task(active_id)
            .await
            .expect("get2")
            .expect("row2")
            .state,
        TransferState::Running,
        "unclaimed forced cancel must not mutate a persisted active row"
    );
    assert!(
        active_paths.part_path.as_path().exists(),
        "unclaimed forced cancel must not unlink another process's active .part"
    );

    // 2. Idle `Queued` row blocked on lock:
    //    - explicit `pause_task` settles `Queued -> Paused` while keeping `.part`.
    //    - caller cancel (even with pause_on_cancel=false) leaves it Paused and keeps `.part`.
    //    - explicit `cancel_task` transitions idle `Paused -> Canceled` and removes `.part`.
    let paused_id = TransferId::new();
    let paused_paths =
        crate::resolve_download_paths(&dl_dir, Path::new("paused.bin"), paused_id, true)
            .expect("paused paths");
    std::fs::write(paused_paths.part_path.as_path(), &payload[..4096]).expect("write paused part");
    let mut paused_task = TransferTask::new(
        Namespace::default(),
        TransferKind::Download,
        payload.len() as u64,
        100,
    );
    paused_task.id = paused_id;
    paused_task.state = TransferState::Queued;
    paused_task.destination = Some(paused_paths.final_path.as_path().to_path_buf());
    paused_task.staging_path = Some(paused_paths.part_path.as_path().to_path_buf());
    engine
        .storage()
        .upsert_task(&paused_task)
        .await
        .expect("seed queued");

    let req_pause = download_req(
        paused_id,
        dl_dir.clone(),
        "paused.bin",
        payload.len() as u64,
        loc.clone(),
    );
    let h_pause = tokio::spawn({
        let eng = engine.clone();
        async move { eng.run_download(req_pause, eng.cancel_token()).await }
    });
    wait_until(
        || engine.is_task_active_in_process(paused_id),
        "h_pause active_tasks registration",
    )
    .await;
    engine
        .pause_task(paused_id)
        .await
        .expect("explicit pause_task on blocked idle queued task");
    assert!(matches!(
        h_pause.await.expect("join_pause"),
        Err(EngineError::Canceled)
    ));
    assert_eq!(
        engine
            .get_task(paused_id)
            .await
            .expect("get_pause")
            .expect("row_pause")
            .state,
        TransferState::Paused,
        "explicit pause_task on blocked idle Queued task must settle to Paused"
    );
    assert!(paused_paths.part_path.as_path().exists());

    let c3 = engine.cancel_token().child_token();
    let req3 = download_req(
        paused_id,
        dl_dir.clone(),
        "paused.bin",
        payload.len() as u64,
        loc.clone(),
    );
    let h3 = tokio::spawn({
        let eng = engine.clone();
        let tok = c3.clone();
        async move { eng.run_download(req3, tok).await }
    });
    wait_until(
        || engine.is_task_active_in_process(paused_id),
        "h3 active_tasks registration",
    )
    .await;
    c3.cancel();
    assert!(matches!(
        h3.await.expect("join3"),
        Err(EngineError::Canceled)
    ));
    assert_eq!(
        engine
            .get_task(paused_id)
            .await
            .expect("get3")
            .expect("row3")
            .state,
        TransferState::Paused,
        "unclaimed caller cancel must not turn an idle Paused task into Canceled"
    );
    assert!(paused_paths.part_path.as_path().exists());

    let req4 = download_req(paused_id, dl_dir, "paused.bin", payload.len() as u64, loc);
    let h4 = tokio::spawn({
        let eng = engine.clone();
        async move { eng.run_download(req4, eng.cancel_token()).await }
    });
    wait_until(
        || engine.is_task_active_in_process(paused_id),
        "h4 active_tasks registration",
    )
    .await;
    engine
        .cancel_task(paused_id)
        .await
        .expect("explicit cancel_task on blocked idle paused task");
    assert!(matches!(
        h4.await.expect("join4"),
        Err(EngineError::Canceled)
    ));
    assert_eq!(
        engine
            .get_task(paused_id)
            .await
            .expect("get4")
            .expect("row4")
            .state,
        TransferState::Canceled,
        "explicit cancel_task on genuinely idle Paused task must still cancel it"
    );
    assert!(
        !paused_paths.part_path.as_path().exists(),
        "explicit cancel_task on idle Paused task must remove its .part"
    );

    let _ = lock_file.unlock();
    drop(lock_file);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn queued_download_cannot_replace_a_legacy_partial_changed_during_the_wait() {
    for restart in [false, true] {
        let tmp = tempdir().expect("tempdir");
        let base = std::fs::canonicalize(tmp.path()).expect("base");
        let backend = InMemBackend::new(8192);
        let loc = backend.doc_location(72);
        let engine = open_in_mem_engine_with(
            &base.join("state"),
            AppConfig {
                limit: 1,
                ..Default::default()
            },
            backend,
        )
        .await;
        let slot = engine
            .pool()
            .acquire_task_slot(Some(8192), &engine.cancel_token())
            .await
            .expect("hold slot");
        let part = base.join("queued.bin.part");
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
        let mut req = download_req(task.id, base.clone(), "queued.bin", 8192, loc);
        req.restart = restart;
        task.destination = Some(base.join("queued.bin"));
        task.staging_path = Some(part.clone());
        task.media = Some(req.media.clone());
        task.state = TransferState::Paused;
        task.bitmap.mark_range_done(0, 4096);
        let original = [6; 4096];
        std::fs::write(&part, original).expect("seed");
        engine
            .storage()
            .upsert_task_with_crc(
                &task,
                Some(tdl_storage::compute_part_header_crc32(&original)),
            )
            .await
            .expect("record");

        let waiter = tokio::spawn({
            let eng = engine.clone();
            async move { eng.run_download(req, eng.cancel_token()).await }
        });
        wait_until(
            || engine.pool().small_queue_in_flight() == 2,
            "download queued",
        )
        .await;
        let changed = [9; 4096];
        std::fs::write(&part, changed).expect("change during wait");
        drop(slot);
        let result = waiter.await.expect("waiter");
        assert_eq!(
            std::fs::read(&part).expect("replacement must survive"),
            changed
        );
        assert!(
            matches!(result, Err(EngineError::UnsafePath(_))),
            "{result:?}"
        );
        let saved = engine
            .get_task(task.id)
            .await
            .expect("lookup")
            .expect("old task");
        assert_eq!(saved.state, TransferState::Paused);
        assert_eq!(saved.bitmap.completed_bytes(), 4096);
        assert!(!base.join("queued.bin").exists());
        engine.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn canceled_slot_waiter_does_not_cancel_or_unlink_concurrently_claimed_task() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let engine = open_in_mem_engine(
        &data_dir,
        AppConfig {
            limit: 1,
            threads: 1,
            ..AppConfig::default()
        },
    )
    .await;
    let payload = MockTelegramCluster::deterministic_bytes(64 * 1024, 0xD4);
    let loc = FileLocation::Document {
        dc_id: 1,
        id: 9117,
        access_hash: 1,
        file_reference: vec![1, 2, 3],
        thumb_size: None,
    };

    let dl_dir = tmp.path().join("slot_race");
    std::fs::create_dir_all(&dl_dir).expect("mkdir");

    // Deterministically occupy the sole global task slot (limit = 1).
    let slot_guard = engine
        .pool()
        .acquire_task_slot(Some(payload.len() as u64), &engine.cancel_token())
        .await
        .expect("hold sole global task slot");
    assert_eq!(engine.pool().small_queue_in_flight(), 1);

    // Seed an idle Paused task `target_id` with a `.part` file.
    let target_id = TransferId::new();
    let target_paths =
        crate::resolve_download_paths(&dl_dir, Path::new("target.bin"), target_id, true)
            .expect("target paths");
    std::fs::write(target_paths.part_path.as_path(), &payload[..4096]).expect("write part");
    let mut target_row = TransferTask::new(
        Namespace::default(),
        TransferKind::Download,
        payload.len() as u64,
        100,
    );
    target_row.id = target_id;
    target_row.state = TransferState::Paused;
    target_row.destination = Some(target_paths.final_path.as_path().to_path_buf());
    target_row.staging_path = Some(target_paths.part_path.as_path().to_path_buf());
    engine
        .storage()
        .upsert_task(&target_row)
        .await
        .expect("seed target");

    // Start `waiter` for `target_id` with `pause_on_cancel = false`; it passes precheck,
    // acquires its small-queue gate permit, and blocks on `global_task_sem` BEFORE claiming.
    let waiter_cancel = engine.cancel_token().child_token();
    let waiter_req = download_req(target_id, dl_dir, "target.bin", payload.len() as u64, loc);
    let waiter = tokio::spawn({
        let eng = engine.clone();
        let tok = waiter_cancel.clone();
        async move { eng.run_download(waiter_req, tok).await }
    });
    wait_until(
        || engine.pool().small_queue_in_flight() >= 2,
        "waiter reaching global task slot queue",
    )
    .await;

    // Simulate another process atomically claiming `target_id` into Running while `waiter` waits
    // for a slot, then cancel `waiter`.
    let mut external_claim = target_row.clone();
    external_claim.state = TransferState::Running;
    engine
        .storage()
        .upsert_task(&external_claim)
        .await
        .expect("external claim running");

    waiter_cancel.cancel();
    assert!(matches!(
        waiter.await.expect("join waiter"),
        Err(EngineError::Canceled)
    ));
    assert_eq!(
        engine
            .get_task(target_id)
            .await
            .expect("get target")
            .expect("target row")
            .state,
        TransferState::Running,
        "canceled slot-waiter must not mutate another process's Running task"
    );
    assert!(
        target_paths.part_path.as_path().exists(),
        "canceled slot-waiter must not unlink another process's active .part"
    );

    drop(slot_guard);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn failed_takeout_cleanup_warns_without_failing_download_or_export() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tdl_protocol::{PeerIdKind, PeerRefData, ProtocolError, TakeoutSessionId};
    struct Hook(AtomicUsize);
    #[async_trait::async_trait]
    impl tdl_testkit::InMemHooks for Hook {
        async fn on_finish_takeout(
            &self,
            _: TakeoutSessionId,
            success: bool,
        ) -> Option<Result<(), ProtocolError>> {
            assert!(success);
            self.0.fetch_add(1, Ordering::SeqCst);
            Some(Err(ProtocolError::TransientDisconnect(
                "simulated finish failure".into(),
            )))
        }
    }
    let temp = tempdir().expect("temp dir");
    let hook = Arc::new(Hook(AtomicUsize::new(0)));
    let mut backend = InMemBackend::with_hooks(1, hook.clone());
    backend.seed_message(
        PeerRefData {
            kind: PeerIdKind::Channel,
            id: 42,
            access_hash: Some(555),
        },
        7,
        8,
        1024,
        "one.bin",
    );
    let engine = open_in_mem_engine_with(temp.path(), AppConfig::default(), backend).await;
    let mut rx = engine.subscribe();
    let download = engine
        .submit_download(
            crate::DownloadOptions {
                sources: vec!["https://t.me/c/42/7".to_owned()],
                dir: temp.path().join("out"),
                takeout: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("download");

    assert_eq!(download.completed.len(), 1);
    assert!(download.failed.is_empty());
    assert!(download.takeout_warning.is_some());
    let export = engine
        .export_chat(
            crate::ChatExportOptions {
                chat: Some("42".into()),
                output: temp.path().join("out.json"),
                takeout: true,
                all: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("export");
    assert!(export.output_path.exists());
    assert!(export.takeout_warning.is_some());
    let mut notices = 0;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev,crate::EngineEvent::LogNotice{level:crate::NoticeLevel::Warn,message,..} if message.contains("Takeout"))
        {
            notices += 1;
        }
    }
    engine.shutdown().await.expect("shutdown");
    assert_eq!(hook.0.load(Ordering::SeqCst), 2);
    assert_eq!(notices, 2);
}
