use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, MediaDescriptor, OriginRef, TransferId, TransferKind, TransferState};
use tdl_engine::{
    CancelToken, EngineConfig, EngineEvent, EngineHandle, KernelDownloadRequest,
    TaskProgressSnapshot,
};
use tdl_protocol::{BackendConfig, GrammersBackend, MtprotoBackend};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::MockTelegramCluster;
use tdl_tui::{
    TuiApp, TuiColorMode, TuiConfig, TuiTheme, TuiView, WorkerUpdate, render, spawn_worker,
};
use tempfile::tempdir;

use crate::bench_backend::{BenchInMemBackend, default_ns, open_bench_engine, sha256_file_stream};
use crate::parity_scenarios::BenchOutput;

pub(super) async fn run_fault_crash_resume(
    scenario: &str,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    const SIZE: u64 = 16 << 20;
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(SIZE as usize, 0x78);
    let expected_hash: [u8; 32] = Sha256::digest(&payload).into();
    let loc = cluster.seed_file(53_005, payload).await;

    let mut total_ns = 0u128;
    let mut last_resumed = 0u64;
    for i in 0..iters {
        let tmp = tempdir()?;
        let state_dir = tmp.path().join("state");
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir)?;
        let task_id = TransferId::new();
        let name = format!("resume_{i}.bin");

        cluster
            .faults
            .update(|f| f.chunk_delay = Some(Duration::from_millis(20)))
            .await;
        {
            let storage = StorageHandle::open(StorageOptions::in_data_dir(&state_dir)).await?;
            let secrets = SecretStore::open(&state_dir, SecretBackendMode::EncryptedFileOnly)?;
            let backend = Arc::new(
                GrammersBackend::connect(
                    cluster.build_client_session(),
                    BackendConfig {
                        max_lanes_per_dc: 4,
                        ..BackendConfig::default()
                    },
                )
                .await?,
            );
            let mut cfg = EngineConfig::from_app_config(AppConfig {
                data_dir: state_dir.clone(),
                threads: 4,
                pool_size: 4,
                ..AppConfig::default()
            })?;
            cfg.disk.progress_emit_interval = Duration::ZERO;
            let engine = EngineHandle::open(
                cfg,
                storage,
                secrets,
                Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
                Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
            )
            .await?;

            let cancel = engine.cancel_token();
            let cancel_trigger = cancel.clone();
            let mut rx = engine.subscribe();
            tokio::spawn(async move {
                while let Ok(ev) = rx.recv().await {
                    if let EngineEvent::TransferProgress(snap) = ev
                        && snap.bytes_done >= SIZE / 4
                    {
                        cancel_trigger.cancel();
                        break;
                    }
                }
            });

            let _ = engine
                .run_download(
                    KernelDownloadRequest {
                        task_id: Some(task_id),
                        namespace: default_ns(),
                        media: MediaDescriptor {
                            file_name: Some(name.clone()),
                            mime_type: None,
                            size: Some(SIZE),
                            location: loc.clone(),
                            origin: OriginRef::Unknown,
                            message_date: None,
                            grouped_id: None,
                            caption: None,
                        },
                        base_dir: out_dir.clone(),
                        relative_path: PathBuf::from(&name),
                        create_base_dir: false,
                        overwrite: true,
                        restart: false,
                        pause_on_cancel: true,
                        takeout: None,
                    },
                    cancel,
                )
                .await;
            engine.shutdown().await?;
            backend.shutdown().await;
        }

        cluster.faults.update(|f| f.chunk_delay = None).await;
        let t0 = Instant::now();
        {
            let storage = StorageHandle::open(StorageOptions::in_data_dir(&state_dir)).await?;
            let secrets = SecretStore::open(&state_dir, SecretBackendMode::EncryptedFileOnly)?;
            let backend = Arc::new(
                GrammersBackend::connect(
                    cluster.build_client_session(),
                    BackendConfig {
                        max_lanes_per_dc: 4,
                        ..BackendConfig::default()
                    },
                )
                .await?,
            );
            let cfg = EngineConfig::from_app_config(AppConfig {
                data_dir: state_dir.clone(),
                threads: 4,
                pool_size: 4,
                ..AppConfig::default()
            })?;
            let engine = EngineHandle::open(
                cfg,
                storage,
                secrets,
                Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
                Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
            )
            .await?;
            engine.reconcile_on_startup().await?;

            let res = engine
                .run_download(
                    KernelDownloadRequest {
                        task_id: Some(task_id),
                        namespace: default_ns(),
                        media: MediaDescriptor {
                            file_name: Some(name.clone()),
                            mime_type: None,
                            size: Some(SIZE),
                            location: loc.clone(),
                            origin: OriginRef::Unknown,
                            message_date: None,
                            grouped_id: None,
                            caption: None,
                        },
                        base_dir: out_dir.clone(),
                        relative_path: PathBuf::from(&name),
                        create_base_dir: false,
                        overwrite: true,
                        restart: false,
                        pause_on_cancel: true,
                        takeout: None,
                    },
                    engine.cancel_token(),
                )
                .await?;
            total_ns += t0.elapsed().as_nanos();
            last_resumed = res.resumed_bytes;
            assert!(res.resumed_bytes > 0, "expected resumed_bytes > 0");
            assert_eq!(sha256_file_stream(&res.destination)?, expected_hash);
            engine.shutdown().await?;
            backend.shutdown().await;
        }
    }

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: total_ns as f64 / iters as f64,
        bytes_per_op: SIZE,
        ops_per_iter: 1,
        extra: serde_json::json!({ "resumed_bytes": last_resumed }),
    })
}

pub(super) async fn run_tui_burst(
    scenario: &str,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    const NUM_TASKS: usize = 100;
    const PROGRESS_EVENTS: usize = 10_000;
    const FRAMES: usize = 200;

    let tmp = tempdir()?;
    let backend = Arc::new(BenchInMemBackend::new(1024));
    let engine = Arc::new(open_bench_engine(tmp.path(), AppConfig::default(), backend).await?);
    let storage = engine.storage().clone();

    let cfg = TuiConfig {
        tick_rate: Duration::from_millis(16),
        metrics_poll_rate: Duration::from_millis(200),
        ..TuiConfig::default()
    };
    let cancel = CancelToken::new();
    let mut worker = spawn_worker(Arc::clone(&engine), storage, cfg.clone(), cancel.clone());

    let mut app = TuiApp::new(cfg, TuiTheme::from_mode(TuiColorMode::Mono));
    let mut terminal = Terminal::new(TestBackend::new(160, 48))?;
    let task_ids: Vec<TransferId> = (0..NUM_TASKS).map(|_| TransferId::new()).collect();

    let mut frame_ns_samples: Vec<f64> = Vec::with_capacity(FRAMES * iters);
    let mut events_delivered = 0usize;

    let start = Instant::now();
    for _ in 0..iters {
        for (idx, &tid) in task_ids.iter().enumerate() {
            app.apply_engine_event(EngineEvent::TaskAdded {
                task_id: tid,
                namespace: default_ns(),
                kind: TransferKind::Download,
                total_bytes: 64 << 20,
                destination: Some(PathBuf::from(format!(
                    "/downloads/测试_media_{idx:03}_clip.mp4"
                ))),
            });
            app.apply_engine_event(EngineEvent::TaskStateChanged {
                task_id: tid,
                from: Some(TransferState::Queued),
                to: TransferState::Running,
                reason: None,
                at_ms: 1_700_000_000_000,
            });
        }

        let per_frame = PROGRESS_EVENTS / FRAMES;
        let views = [
            TuiView::Transfers,
            TuiView::Queue,
            TuiView::History,
            TuiView::Network,
        ];
        for f_idx in 0..FRAMES {
            for e_idx in 0..per_frame {
                let global = f_idx * per_frame + e_idx;
                let tid = task_ids[global % NUM_TASKS];
                let chunks = ((global / NUM_TASKS) % 128) as u64 + 1;
                app.apply_worker_update(WorkerUpdate::EngineEvent(Box::new(
                    EngineEvent::TransferProgress(TaskProgressSnapshot {
                        task_id: tid,
                        namespace: default_ns(),
                        kind: TransferKind::Download,
                        state: TransferState::Running,
                        bytes_done: chunks * 512 * 1024,
                        total_bytes: 64 << 20,
                        chunks_done: chunks,
                        total_chunks: 128,
                        bytes_per_sec: 52_428_800 + (global as u64 % 10_000),
                        eta_seconds: Some(12),
                        active_workers: 4,
                        target_workers: 4,
                        updated_at_ms: 1_700_000_000_000 + global as i64,
                    }),
                )));
                events_delivered += 1;
            }
            while let Ok(upd) = worker.update_rx.try_recv() {
                app.apply_worker_update(upd);
            }
            app.active_view = views[f_idx % views.len()];
            app.on_tick();
            let ft0 = Instant::now();
            terminal.draw(|f| render(f, &mut app))?;
            frame_ns_samples.push(ft0.elapsed().as_nanos() as f64);
        }
    }
    let elapsed = start.elapsed();

    cancel.cancel();
    let _ = worker.join_handle.await;
    if let Ok(eng) = Arc::try_unwrap(engine) {
        eng.shutdown().await?;
    }

    frame_ns_samples.sort_by(|a, b| a.total_cmp(b));
    let median_frame_ms = frame_ns_samples[frame_ns_samples.len() / 2] / 1e6;
    let p95_idx = ((frame_ns_samples.len() - 1) * 95) / 100;
    let p95_frame_ms = frame_ns_samples[p95_idx] / 1e6;
    let max_frame_ms = frame_ns_samples.last().copied().unwrap_or(0.0) / 1e6;

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: 0,
        ops_per_iter: (PROGRESS_EVENTS + FRAMES) as u64,
        extra: serde_json::json!({
            "tasks": NUM_TASKS,
            "events_delivered": events_delivered,
            "frames": frame_ns_samples.len(),
            "frame_median_ms": median_frame_ms,
            "frame_p95_ms": p95_frame_ms,
            "frame_max_ms": max_frame_ms,
        }),
    })
}
