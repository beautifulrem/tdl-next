use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, MediaDescriptor, Namespace, OriginRef, TransferId, TransferState};
use tdl_engine::{EngineConfig, EngineError, EngineEvent, EngineHandle, KernelDownloadRequest};
use tdl_protocol::{BackendConfig, FileLocation, GrammersBackend, MtprotoBackend};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::MockTelegramCluster;
use tempfile::tempdir;

mod common;

use common::setup_engine;

#[tokio::test]
async fn disk_full_and_finalize_rename_failure_preserve_part_and_surface_error() {
    // 1. Verify ENOSPC (errno 28) maps to typed EngineError::DiskFull with path context.
    let enospc_err = std::io::Error::from_raw_os_error(28);
    let mapped = EngineError::from_io_with_path("/mnt/full/target.bin", enospc_err);
    assert!(
        matches!(
            mapped,
            EngineError::DiskFull { ref path, .. } if path == "/mnt/full/target.bin"
        ),
        "expected DiskFull, got {mapped:?}"
    );

    // 2. Real finalize rename failure: make out_dir read-only (0o555) AFTER `.part` is opened
    // and chunks are written, so `BoundedDiskWriter::finalize` `std::fs::rename` fails cleanly.
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(1_048_576, 0x7a);
    let loc = cluster.seed_file(7701, payload.clone()).await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(80)))
        .await;
    let (tmp, engine, backend) = setup_engine(
        &cluster,
        AppConfig {
            threads: 1,
            ..AppConfig::default()
        },
    )
    .await;

    let out_dir = tmp.path().join("finalize_fail_out");
    std::fs::create_dir_all(&out_dir).expect("mkdir out");

    let task_id = TransferId::new();
    let mut rx = engine.subscribe();
    let mut rx_watch = engine.subscribe();
    let out_dir_watch = out_dir.clone();
    let faults_clone = cluster.faults.clone();
    tokio::spawn(async move {
        while let Ok(ev) = rx_watch.recv().await {
            if let EngineEvent::TransferProgress(snap) = ev
                && snap.task_id == task_id
                && snap.bytes_done >= 524_288
            {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(
                        &out_dir_watch,
                        std::fs::Permissions::from_mode(0o555),
                    );
                }
                #[cfg(not(unix))]
                {
                    let blocker = out_dir_watch.join("blocked_target.bin");
                    if std::fs::write(&blocker, b"readonly").is_ok()
                        && let Ok(meta) = std::fs::metadata(&blocker)
                    {
                        let mut perms = meta.permissions();
                        perms.set_readonly(true);
                        let _ = std::fs::set_permissions(&blocker, perms);
                    }
                }
                faults_clone.update(|f| f.chunk_delay = None).await;
                break;
            }
        }
    });

    let err = engine
        .run_download(
            KernelDownloadRequest {
                task_id: Some(task_id),
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("blocked_target.bin".into()),
                    mime_type: Some("application/octet-stream".into()),
                    size: Some(payload.len() as u64),
                    location: loc,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("blocked_target.bin"),
                create_base_dir: false,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect_err("finalize rename inside 0o555 directory must fail");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&out_dir, std::fs::Permissions::from_mode(0o755));
    }
    #[cfg(not(unix))]
    {
        let blocker = out_dir.join("blocked_target.bin");
        if let Ok(meta) = std::fs::metadata(&blocker) {
            let mut perms = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(&blocker, perms);
        }
        let _ = std::fs::remove_file(&blocker);
    }

    assert!(
        matches!(err, EngineError::PermissionDenied(_)),
        "expected EngineError::PermissionDenied on rename failure, got {err:?}"
    );

    // .part staging file and SQLite bitmap must remain intact, and task must be Failed.
    let task = engine
        .get_task(task_id)
        .await
        .expect("get task")
        .expect("task exists");
    assert_eq!(task.state, TransferState::Failed);
    let part_path = task.staging_path.expect("staging_path recorded");
    assert!(
        part_path.exists(),
        ".part file must be preserved on rename failure"
    );
    let bitmap = engine
        .storage()
        .get_resume_bitmap(task_id)
        .await
        .expect("bitmap")
        .expect("bitmap exists");
    assert!(bitmap.completed_bytes() > 0);

    let mut saw_failed_event = false;
    while let Ok(ev) = rx.try_recv() {
        if let EngineEvent::TaskStateChanged {
            task_id: tid,
            to: TransferState::Failed,
            ..
        } = ev
            && tid == task_id
        {
            saw_failed_event = true;
        }
    }
    assert!(saw_failed_event, "expected TaskStateChanged(Failed) event");

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn cancellation_cleans_staging_and_releases_pool_slots() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x5c);
    let loc = cluster.seed_file(7702, payload.clone()).await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(80)))
        .await;

    let (tmp, engine, backend) = setup_engine(
        &cluster,
        AppConfig {
            threads: 1,
            ..AppConfig::default()
        },
    )
    .await;
    let out_dir = tmp.path().join("cancel_out");
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    // 1. Download cancel with pause_on_cancel = false transitions to Canceled and releases pool slots.
    let tid = TransferId::new();
    let cancel = engine.cancel_token();
    let c_trig = cancel.clone();
    let mut rx = engine.subscribe();
    tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if let EngineEvent::TransferProgress(snap) = ev
                && snap.task_id == tid
                && snap.bytes_done >= 524_288
            {
                c_trig.cancel();
                break;
            }
        }
    });
    let err = engine
        .run_download(
            KernelDownloadRequest {
                task_id: Some(tid),
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("cancel_me.bin".into()),
                    mime_type: None,
                    size: Some(payload.len() as u64),
                    location: loc,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("cancel_me.bin"),
                create_base_dir: false,
                overwrite: true,
                restart: false,
                pause_on_cancel: false,
                takeout: None,
            },
            cancel,
        )
        .await
        .expect_err("canceled");
    assert!(err.is_canceled());

    let task = engine
        .get_task(tid)
        .await
        .expect("get task")
        .expect("task exists");
    assert_eq!(task.state, TransferState::Canceled);
    let telemetry = engine.pool_metrics().await;
    assert_eq!(telemetry.total_in_flight, 0);

    // 2. Forward clone cancellation cleans up data_dir/staging completely.
    cluster
        .seed_channel(tdl_testkit::MockChannelSpec {
            id: 7703,
            access_hash: 770_333,
            title: "Restricted Src".into(),
            username: Some("restr7703".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: true,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(tdl_testkit::MockChannelSpec {
            id: 7704,
            access_hash: 770_444,
            title: "Dst".into(),
            username: Some("dst7704".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    let fwd_loc = cluster.seed_file(7705, payload.clone()).await;
    cluster
        .seed_message(tdl_testkit::MockMessageSpec {
            id: 1,
            peer_id: 7703,
            grouped_id: None,
            text: "restricted media".into(),
            file_id: match fwd_loc {
                FileLocation::Document { id, .. } => id,
                _ => unreachable!(),
            },
            file_name: "restricted.bin".into(),
            dc_id: 1,
            file_ref: vec![0xaa, 0xbb, 0xcc, 0xdd],
        })
        .await;

    let fwd_cancel = engine.cancel_token();
    let fwd_trig = fwd_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        fwd_trig.cancel();
    });
    let fwd_err = engine
        .submit_forward(
            tdl_engine::ForwardOptions {
                from: vec!["https://t.me/restr7703/1".into()],
                to: Some("dst7704".into()),
                mode: tdl_engine::ForwardMode::Clone,
                ..Default::default()
            },
            fwd_cancel,
        )
        .await
        .expect_err("forward canceled");
    assert!(fwd_err.is_canceled());

    assert!(
        engine.config().app.data_dir.starts_with(tmp.path()),
        "engine data_dir {:?} must be isolated under TempDir {:?}",
        engine.config().app.data_dir,
        tmp.path()
    );
    let staging_dir = engine.config().app.data_dir.join("staging");
    if staging_dir.exists() {
        let entries: Vec<_> = std::fs::read_dir(&staging_dir)
            .expect("read staging")
            .collect();
        assert!(
            entries.is_empty(),
            "data_dir/staging must be empty after forward cancel, found {entries:?}"
        );
    }
    assert_eq!(engine.pool_metrics().await.total_in_flight, 0);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn real_sigkill_mid_transfer_reconciles_wal_and_resumes_cleanly() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(3 * 1024 * 1024, 0x6b);
    let loc = cluster.seed_file(7801, payload.clone()).await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(90)))
        .await;

    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&data_dir).expect("mkdir state");
    std::fs::create_dir_all(&out_dir).expect("mkdir out");

    let session_json_path = tmp.path().join("session.json");
    let snapshot = cluster.build_client_session().export_snapshot();
    std::fs::write(
        &session_json_path,
        serde_json::to_vec(&snapshot).expect("serialize snapshot"),
    )
    .expect("write session.json");

    let loc_json_path = tmp.path().join("loc.json");
    std::fs::write(
        &loc_json_path,
        serde_json::to_vec(&loc).expect("serialize loc"),
    )
    .expect("write loc.json");

    let task_id = TransferId::new();
    let exe = std::env::current_exe().expect("current_exe");
    let mut child = Command::new(exe)
        .args(["--exact", "sigkill_child_download_worker", "--nocapture"])
        .env("TDLN_SIGKILL_CHILD", "1")
        .env("TDLN_SIGKILL_DATA_DIR", &data_dir)
        .env("TDLN_SIGKILL_OUT_DIR", &out_dir)
        .env("TDLN_SIGKILL_SESSION_JSON", &session_json_path)
        .env("TDLN_SIGKILL_LOC_JSON", &loc_json_path)
        .env("TDLN_SIGKILL_TASK_ID", task_id.to_string())
        .env("TDLN_SIGKILL_TOTAL_LEN", payload.len().to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn child worker");

    let stdout = child.stdout.take().expect("child stdout");
    let ready = tokio::task::spawn_blocking(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            if line.trim() == "READY_FOR_SIGKILL" {
                return true;
            }
            line.clear();
        }
        false
    });

    let got_signal = tokio::time::timeout(Duration::from_secs(20), ready)
        .await
        .expect("child timed out before READY_FOR_SIGKILL")
        .expect("join reader");
    assert!(
        got_signal,
        "child exited before signaling READY_FOR_SIGKILL"
    );

    // Deliver genuine OS SIGKILL mid-transfer!
    child.kill().expect("SIGKILL child");
    let status = child.wait().expect("wait killed child");
    assert!(!status.success(), "killed child must not exit 0");

    // Reopen SQLite WAL + reconcile + resume to completion.
    cluster.faults.update(|f| f.chunk_delay = None).await;
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("reopen storage after SIGKILL");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");
    let backend = Arc::new(
        GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
            .await
            .expect("connect"),
    );
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    })
    .expect("cfg");
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
    )
    .await
    .expect("reopen engine");

    let report = engine.reconcile_on_startup().await.expect("reconcile");
    assert!(
        report.paused_interrupted.contains(&task_id),
        "interrupted task must transition to Paused on reconcile: {report:?}"
    );
    assert!(
        report.preserved_for_resume.contains(&task_id),
        "partial .part must be preserved for resume: {report:?}"
    );

    let res = engine
        .run_download(
            KernelDownloadRequest {
                task_id: Some(task_id),
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("sigkill_resume.bin".into()),
                    mime_type: Some("application/octet-stream".into()),
                    size: Some(payload.len() as u64),
                    location: loc,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("sigkill_resume.bin"),
                create_base_dir: false,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("resume after SIGKILL completes");

    assert!(
        res.resumed_bytes >= 524_288,
        "expected >=512KiB resumed bytes after SIGKILL, got {}",
        res.resumed_bytes
    );
    assert_eq!(
        Sha256::digest(std::fs::read(&res.destination).expect("read final")),
        Sha256::digest(&payload)
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn sigkill_child_download_worker() {
    if std::env::var("TDLN_SIGKILL_CHILD").is_err() {
        return;
    }
    let data_dir = PathBuf::from(std::env::var("TDLN_SIGKILL_DATA_DIR").expect("data_dir"));
    let out_dir = PathBuf::from(std::env::var("TDLN_SIGKILL_OUT_DIR").expect("out_dir"));
    let session_bytes =
        std::fs::read(std::env::var("TDLN_SIGKILL_SESSION_JSON").expect("session json"))
            .expect("read session");
    let snapshot: tdl_protocol::SessionSnapshot =
        serde_json::from_slice(&session_bytes).expect("parse session");
    let loc_bytes =
        std::fs::read(std::env::var("TDLN_SIGKILL_LOC_JSON").expect("loc json")).expect("read loc");
    let loc: FileLocation = serde_json::from_slice(&loc_bytes).expect("parse loc");
    let task_id: TransferId = std::env::var("TDLN_SIGKILL_TASK_ID")
        .expect("task_id")
        .parse()
        .expect("parse task_id");
    let total_len: u64 = std::env::var("TDLN_SIGKILL_TOTAL_LEN")
        .expect("total_len")
        .parse()
        .expect("parse total_len");

    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");
    let session = Arc::new(tdl_protocol::TdlSession::from_snapshot(snapshot));
    let backend = Arc::new(
        GrammersBackend::connect(session, BackendConfig::default())
            .await
            .expect("connect"),
    );
    let mut cfg = EngineConfig::from_app_config(AppConfig {
        data_dir,
        threads: 1,
        ..AppConfig::default()
    })
    .expect("cfg");
    cfg.disk.progress_emit_interval = Duration::ZERO;
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
    )
    .await
    .expect("open");

    let mut rx = engine.subscribe();
    let st_flush = engine.storage().clone();
    tokio::spawn(async move {
        use std::io::Write;
        while let Ok(ev) = rx.recv().await {
            if let EngineEvent::TransferProgress(snap) = ev
                && snap.bytes_done >= 524_288
            {
                let _ = st_flush.flush().await;
                println!("READY_FOR_SIGKILL");
                let _ = std::io::stdout().flush();
                break;
            }
        }
    });

    let _ = engine
        .run_download(
            KernelDownloadRequest {
                task_id: Some(task_id),
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("sigkill_resume.bin".into()),
                    mime_type: Some("application/octet-stream".into()),
                    size: Some(total_len),
                    location: loc,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("sigkill_resume.bin"),
                create_base_dir: false,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await;
}

#[tokio::test]
async fn reconcile_on_startup_skips_active_tasks_while_transfer_lock_held() {
    let cluster = MockTelegramCluster::start().await;
    let tmp = tempdir().expect("tmp");
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).expect("mkdir");

    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
    let backend = Arc::new(
        GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
            .await
            .expect("connect"),
    );
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    })
    .expect("cfg");
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
    )
    .await
    .expect("open engine");

    let mut task = tdl_core::TransferTask::new(
        Namespace::default(),
        tdl_core::TransferKind::Download,
        8192,
        1_000,
    );
    let tid = task.id;
    engine.storage().upsert_task(&task).await.expect("upsert");
    task = engine
        .storage()
        .update_task_state(tid, TransferState::Running, None, None, 1_001)
        .await
        .expect("running");
    assert_eq!(task.state, TransferState::Running);

    let lock_path = data_dir.join("tdln.transfer.lock");
    let shared_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open lock");
    shared_lock.lock_shared().expect("lock_shared");

    let report_locked = engine
        .reconcile_on_startup()
        .await
        .expect("reconcile while locked");
    assert!(report_locked.paused_interrupted.is_empty());
    let still_running = engine
        .get_task(tid)
        .await
        .expect("get task")
        .expect("exists");
    assert_eq!(still_running.state, TransferState::Running);

    shared_lock.unlock().expect("unlock shared transfer lock");
    drop(shared_lock);

    let report_unlocked = engine
        .reconcile_on_startup()
        .await
        .expect("reconcile after unlock");
    assert!(report_unlocked.paused_interrupted.contains(&tid));
    let paused = engine
        .get_task(tid)
        .await
        .expect("get task")
        .expect("exists");
    assert_eq!(paused.state, TransferState::Paused);

    let _ = engine.shutdown().await;
    backend.shutdown().await;
}
