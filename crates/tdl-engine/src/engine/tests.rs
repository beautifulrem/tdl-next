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

mod sessions;
mod transfers;

#[tokio::test]
async fn exhausted_rpc_retries_preserve_the_final_shared_cooldown() {
    use crate::services::retry_rpc_raw;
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
            retry_rpc_raw(&engine, Some(&peer), &cancel, op),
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
    use crate::{EngineEvent, services::retry_rpc};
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
    let mut send = Box::pin(retry_rpc(&engine, Some(&peer), &cancel, || {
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

#[derive(Default)]
struct FailedFinish(std::sync::Mutex<Vec<bool>>);

#[async_trait::async_trait]
impl tdl_testkit::InMemHooks for FailedFinish {
    async fn on_finish_takeout(
        &self,
        _: tdl_protocol::TakeoutSessionId,
        success: bool,
    ) -> Option<Result<(), tdl_protocol::ProtocolError>> {
        self.0.lock().expect("finish log").push(success);
        Some(Err(tdl_protocol::ProtocolError::TransientDisconnect(
            "simulated finish failure".into(),
        )))
    }
}

#[tokio::test]
async fn shutdown_reports_failed_takeout_cleanup_and_finishes_other_leases() {
    let temp = tempdir().expect("temp dir");
    let hook = Arc::new(FailedFinish::default());
    let backend = InMemBackend::with_hooks(1, hook.clone());
    let engine = open_in_mem_engine_with(temp.path(), AppConfig::default(), backend).await;
    let mut leases = Vec::new();
    for files in [true, false] {
        let cfg = tdl_protocol::TakeoutConfig {
            files,
            ..Default::default()
        };
        leases.push(
            engine
                .acquire_takeout(cfg, &engine.cancel_token())
                .await
                .expect("takeout"),
        );
    }
    let result = engine.shutdown().await;
    drop(leases);
    assert_eq!(*hook.0.lock().expect("finish log"), [false, false]);
    assert!(
        result
            .expect_err("cleanup failed")
            .to_string()
            .contains("simulated finish failure")
    );
}

#[tokio::test]
async fn failed_takeout_cleanup_warns_without_failing_download_or_export() {
    use tdl_protocol::{PeerIdKind, PeerRefData};

    let temp = tempdir().expect("temp dir");
    let hook = Arc::new(FailedFinish::default());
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
    assert_eq!(*hook.0.lock().expect("finish log"), [true, true]);
    assert_eq!(notices, 2);
}
