use super::*;

#[tokio::test]
async fn resuming_upload_with_a_different_path_sends_every_part() {
    check_discarded_upload_state("original.bin", true).await;
}

#[tokio::test]
async fn resuming_a_legacy_upload_without_a_source_digest_sends_every_part() {
    check_discarded_upload_state("replacement.bin", false).await;
}

#[tokio::test]
async fn read_only_engine_refuses_a_kernel_upload() {
    let cluster = MockTelegramCluster::start().await;
    let app = AppConfig {
        read_only: true,
        ..AppConfig::default()
    };
    let (tmp, engine, _backend) = setup_engine(&cluster, app).await;
    let source = tmp.path().join("source.bin");
    std::fs::write(&source, [7; 4096]).expect("write source");
    let err = engine
        .run_upload(
            upload_request(None, source, "source.bin"),
            engine.cancel_token(),
        )
        .await
        .expect_err("a read-only engine uploads nothing");
    assert!(matches!(err, EngineError::Policy(_)), "{err:?}");
    let sent = cluster.audit_log().await;
    assert!(
        !sent.iter().any(|e| e.rpc_name.starts_with("upload.")),
        "{sent:?}"
    );
}

async fn check_discarded_upload_state(saved_name: &str, has_digest: bool) {
    use tdl_core::{TransferKind, TransferTask};

    let cluster = MockTelegramCluster::start().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let replacement = tmp.path().join("replacement.bin");
    let payload = vec![0x94; 1_048_576];
    std::fs::write(&replacement, &payload).expect("write source");
    let mut task = TransferTask::new(
        Namespace::default(),
        TransferKind::Upload,
        payload.len() as u64,
        100,
    );
    task.destination = Some(tmp.path().join(saved_name));
    task.bitmap.mark_range_done(0, 524_288);
    engine
        .storage()
        .upsert_task(&task)
        .await
        .expect("upsert task");
    let mtime_secs = std::fs::metadata(&replacement)
        .expect("metadata")
        .modified()
        .expect("mtime")
        .duration_since(UNIX_EPOCH)
        .expect("after epoch")
        .as_secs();
    let mut resume_state =
        serde_json::json!({ "file_id": 42, "part_size": 524_288, "mtime_secs": mtime_secs });
    if has_digest {
        let mut digest = Sha256::new();
        for part in payload.chunks(524_288) {
            digest.update(Sha256::digest(part));
        }
        resume_state["parts_sha256"] = serde_json::json!(digest.finalize().to_vec());
    }
    engine
        .storage()
        .save_app_metadata(
            &format!("upload_state:{}", task.id),
            &resume_state.to_string(),
            101,
        )
        .await
        .expect("save resume state");
    let uploaded = engine
        .run_upload(
            upload_request(Some(task.id), replacement.clone(), "replacement.bin"),
            engine.cancel_token(),
        )
        .await
        .expect("upload replacement");
    let (data, _) = cluster
        .get_uploaded_file(uploaded.descriptor.file_id)
        .await
        .expect("uploaded source");
    assert_eq!(data.len(), payload.len());
    assert_eq!(data, payload);
    assert_eq!(
        engine
            .get_task(task.id)
            .await
            .expect("load task")
            .expect("task")
            .destination,
        Some(replacement)
    );
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn restarted_upload_failed_on_first_part_has_fresh_progress() {
    let cluster = MockTelegramCluster::start().await;
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let cfg = EngineConfig {
        app: AppConfig {
            data_dir: data_dir.clone(),
            threads: 1,
            ..AppConfig::default()
        },
        max_chunk_retries: 0,
        ..EngineConfig::default()
    };
    let (engine, backend) = open_engine_with_config_in_dir(&cluster, &data_dir, cfg).await;
    let path = tmp.path().join("restart.bin");
    let id = TransferId::new();
    let mut req = upload_request(Some(id), path.clone(), "restart.bin");
    std::fs::write(&path, [1; 4096]).expect("first upload");
    engine
        .run_upload(req.clone(), engine.cancel_token())
        .await
        .expect("complete first attempt");
    std::fs::write(&path, [2; 8192]).expect("replacement source");
    cluster
        .faults
        .update(|f| f.drop_tcp_after_save_part_requests = Some(0))
        .await;
    req.restart = true;
    engine
        .run_upload(req, engine.cancel_token())
        .await
        .expect_err("first chunk must fail");
    let task = engine.get_task(id).await.expect("read").expect("task");
    assert_eq!(task.state, TransferState::Failed);
    let live = engine
        .snapshot()
        .await
        .tasks
        .into_iter()
        .find(|s| s.task_id == id)
        .expect("snapshot");
    assert_eq!(live.state, task.state);
    assert_eq!((live.bytes_done, live.total_bytes), (0, 8192));
    assert_eq!(live.chunks_done, 0);
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn resuming_upload_restarts_after_same_second_source_change() {
    check_upload_source_replacement(900, 2 * 524_288).await;
}

#[tokio::test]
async fn resuming_upload_restarts_when_replacement_preserves_the_exact_timestamp() {
    check_upload_source_replacement(100, 2 * 524_288).await;
    check_upload_source_replacement(100, 11 * 1024 * 1024).await;
}

async fn check_upload_source_replacement(new_millis: u64, size: usize) {
    let cluster = MockTelegramCluster::start().await;
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let cfg = EngineConfig {
        app: AppConfig {
            data_dir: data_dir.clone(),
            threads: 1,
            ..AppConfig::default()
        },
        max_chunk_retries: 0,
        ..EngineConfig::default()
    };
    let (engine, backend) = open_engine_with_config_in_dir(&cluster, &data_dir, cfg).await;
    let path = tmp.path().join("same-second.bin");
    let write_source = |payload: &[u8], millis| {
        let mut file = std::fs::File::create(&path).expect("open source for writing");
        file.write_all(payload).expect("write source");
        let mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_000) + Duration::from_millis(millis);
        file.set_times(std::fs::FileTimes::new().set_modified(mtime))
            .expect("set source mtime");
        file.metadata()
            .expect("source metadata")
            .modified()
            .expect("source mtime")
            .duration_since(UNIX_EPOCH)
            .expect("after epoch")
    };
    let old = vec![0x21; size];
    let new = vec![0x79; old.len()];
    let old_time = write_source(&old, 100);
    let task_id = TransferId::new();
    let req = upload_request(Some(task_id), path.clone(), "same-second.bin");
    cluster
        .faults
        .update(|f| f.drop_tcp_after_save_part_requests = Some(1))
        .await;
    let err = engine
        .run_upload(req.clone(), engine.cancel_token())
        .await
        .expect_err("interrupt upload");
    assert!(matches!(err, EngineError::Protocol(_)));
    let task = engine
        .get_task(task_id)
        .await
        .expect("load task")
        .expect("persisted task");
    assert_eq!(task.bitmap.completed_bytes(), 524_288);
    let new_time = write_source(&new, new_millis);
    assert_eq!(old_time.as_secs(), new_time.as_secs());
    assert_eq!(old_time == new_time, new_millis == 100);
    let uploaded = engine
        .run_upload(req, engine.cancel_token())
        .await
        .expect("upload edited source");
    let (payload, _) = cluster
        .get_uploaded_file(uploaded.descriptor.file_id)
        .await
        .expect("uploaded file");
    assert_eq!(
        Sha256::digest(payload),
        Sha256::digest(&new),
        "old parts must not survive"
    );
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn upload_rejects_source_edited_during_transfer() {
    struct EditOnFirstLane {
        path: PathBuf,
        edited: AtomicBool,
    }

    #[async_trait]
    impl InMemHooks for EditOnFirstLane {
        async fn on_acquire_lane(&self, _dc_id: i32) -> Option<Result<LaneLease, ProtocolError>> {
            if !self.edited.swap(true, Ordering::AcqRel) {
                let mut file = std::fs::File::create(&self.path).expect("open source for editing");
                file.write_all(b"replacement").expect("replace contents");
                file.set_times(
                    std::fs::FileTimes::new()
                        .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_002)),
                )
                .expect("set modified time");
            }
            None
        }
    }

    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let path = tmp.path().join("source.bin");
    {
        let mut file = std::fs::File::create(&path).expect("write initial source");
        file.write_all(b"old payload")
            .expect("write initial source");
        file.set_times(
            std::fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
        )
        .expect("set modified time");
    }
    // "old payload" and "replacement" must be equal-length fixtures.
    assert_eq!(b"old payload".len(), b"replacement".len());
    let mock = Arc::new(InMemBackend::with_hooks(
        1,
        Arc::new(EditOnFirstLane {
            path: path.clone(),
            edited: AtomicBool::new(false),
        }),
    ));
    let cfg = EngineConfig {
        app: AppConfig {
            data_dir: data_dir.clone(),
            threads: 1,
            ..AppConfig::default()
        },
        ..EngineConfig::default()
    };
    let engine = open_engine(&data_dir, cfg, &mock).await;
    let task_id = TransferId::new();
    let req = upload_request(Some(task_id), path, "source.bin");
    let err = engine
        .run_upload(req.clone(), engine.cancel_token())
        .await
        .expect_err("must not finalize an upload from a changed file");
    assert!(
        matches!(err, EngineError::Integrity(ref msg) if msg.contains("changed during upload")),
        "got {err:?}"
    );
    assert_eq!(
        engine
            .get_task(task_id)
            .await
            .expect("load task")
            .expect("task")
            .state,
        TransferState::Failed
    );
    let retry = engine
        .run_upload(req, engine.cancel_token())
        .await
        .expect("upload replacement");
    assert_eq!(
        retry.descriptor.md5_checksum,
        format!("{:x}", md5::compute(b"replacement"))
    );
    assert_eq!(
        mock.uploaded_parts(),
        2,
        "retry must resend the previously recorded part"
    );
    engine.shutdown().await.expect("shutdown");
}
