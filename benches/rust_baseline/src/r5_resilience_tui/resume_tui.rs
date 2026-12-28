use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tdl_core::{AppConfig, TransferId, TransferKind, TransferState, TransferTask};
use tdl_engine::{
    EngineError, EngineEvent, EngineHandle, KernelDownloadRequest, TaskProgressSnapshot,
};
use tdl_protocol::ProxyConfig;
use tdl_storage::TransferHistoryEntry;
use tdl_testkit::MockTelegramCluster;
use tdl_tui::{TuiApp, TuiColorMode, TuiConfig, TuiTheme, TuiView, WorkerUpdate, render};
use tempfile::tempdir;

use crate::bench_backend::{
    bench_download_request, default_ns, seed_checked_file, sha256_file_stream, transfer_dirs,
};
use crate::parity_scenarios::BenchOutput;
use crate::r5_transfer::open_mtproto_engine_in;

async fn interrupt_download(
    engine: &EngineHandle,
    request: KernelDownloadRequest,
    after_bytes: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let cancel = engine.cancel_token();
    let mut rx = engine.subscribe();
    let mut download = std::pin::pin!(engine.run_download(request, cancel.clone()));
    let result = loop {
        tokio::select! {
            result = &mut download => break result,
            event = rx.recv() => match event {
                Ok(EngineEvent::TransferProgress(snap)) if snap.bytes_done >= after_bytes => {
                    cancel.cancel();
                    break download.await;
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break download.await,
            }
        }
    };
    match result {
        Err(EngineError::Canceled) => Ok(()),
        Err(err) => Err(err.into()),
        Ok(_) => Err("download completed before the interruption".into()),
    }
}

pub(super) async fn run_fault_crash_resume(
    scenario: &str,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    const SIZE: u64 = 16 << 20;
    let cluster = MockTelegramCluster::start().await;
    let (loc, expected_hash) = seed_checked_file(&cluster, 53_005, SIZE, 0x78).await;

    let mut total_ns = 0u128;
    let mut total_resumed = 0u128;
    let mut total_phase1_rpcs = 0u128;
    let mut total_phase2_rpcs = 0u128;
    let mut total_duplicate_rpcs = 0u128;
    let mut total_actual_bytes_served = 0u128;
    let mut total_all_bytes_served = 0u128;
    let mut total_retransmitted_bytes = 0u128;
    let mut total_storage_bitmap_flushes = 0u128;
    for i in 0..iters {
        let tmp = tempdir()?;
        let (state_dir, out_dir) = transfer_dirs(tmp.path())?;
        let mut request =
            bench_download_request(out_dir, format!("resume_{i}.bin"), SIZE, loc.clone());
        request.task_id = Some(TransferId::new());
        request.media.mime_type = None;
        request.restart = false;

        let open = |interval| {
            open_mtproto_engine_in(
                &cluster,
                &state_dir,
                AppConfig {
                    threads: 4,
                    pool_size: 4,
                    ..AppConfig::default()
                },
                ProxyConfig::Direct,
                interval,
            )
        };

        let (bytes_before_p1, recs_before_p1) = cluster.get_file_metrics().await;
        cluster
            .faults
            .update(|f| f.chunk_delay = Some(Duration::from_millis(20)))
            .await;
        {
            let (engine, backend) = open(Some(Duration::ZERO)).await?;
            let result = interrupt_download(&engine, request.clone(), SIZE / 4).await;
            engine.shutdown().await?;
            backend.shutdown().await;
            result?;
        }
        let (bytes_after_p1, recs_after_p1) = cluster.get_file_metrics().await;
        let p1_recs = &recs_after_p1[recs_before_p1.len()..];
        let p1_rpcs = p1_recs.len() as u64;
        let p1_bytes = bytes_after_p1.saturating_sub(bytes_before_p1);

        cluster.faults.update(|f| f.chunk_delay = None).await;
        let t0 = Instant::now();
        let phase2_flushes;
        {
            let (engine, backend) = open(None).await?;
            engine.reconcile_on_startup().await?;
            let flushes_before = engine.storage().metrics().total_bitmap_flushes;

            let res = engine.run_download(request, engine.cancel_token()).await?;
            total_ns += t0.elapsed().as_nanos();
            total_resumed += u128::from(res.resumed_bytes);
            assert!(
                (1..SIZE).contains(&res.resumed_bytes),
                "expected a partial resume"
            );
            assert_eq!(sha256_file_stream(&res.destination)?, expected_hash);
            phase2_flushes = engine
                .storage()
                .metrics()
                .total_bitmap_flushes
                .saturating_sub(flushes_before);
            engine.shutdown().await?;
            backend.shutdown().await;
        }
        let (bytes_after_p2, recs_after_p2) = cluster.get_file_metrics().await;
        let p2_recs = &recs_after_p2[recs_after_p1.len()..];
        let p2_rpcs = p2_recs.len() as u64;
        let p2_bytes = bytes_after_p2.saturating_sub(bytes_after_p1);

        let mut seen_offsets = HashSet::new();
        let mut dup_rpcs = 0u64;
        let mut retrans_bytes = 0u64;
        for rec in p1_recs.iter().chain(p2_recs.iter()) {
            if !seen_offsets.insert(rec.offset) {
                dup_rpcs += 1;
                retrans_bytes = retrans_bytes.saturating_add(rec.served_len as u64);
            }
        }

        total_phase1_rpcs += u128::from(p1_rpcs);
        total_phase2_rpcs += u128::from(p2_rpcs);
        total_duplicate_rpcs += u128::from(dup_rpcs);
        total_actual_bytes_served += u128::from(p2_bytes);
        total_all_bytes_served += u128::from(p1_bytes.saturating_add(p2_bytes));
        total_retransmitted_bytes += u128::from(retrans_bytes);
        total_storage_bitmap_flushes += u128::from(phase2_flushes);
    }

    let n = iters as u128;
    let resumed_bytes = (total_resumed / n) as u64;
    Ok(BenchOutput {
        bytes_per_op: SIZE - resumed_bytes,
        extra: serde_json::json!({
            "resumed_bytes": resumed_bytes,
            "phase1_rpcs": (total_phase1_rpcs / n) as u64,
            "phase2_rpcs": (total_phase2_rpcs / n) as u64,
            "duplicate_rpcs": (total_duplicate_rpcs / n) as u64,
            "actual_bytes_served": (total_actual_bytes_served / n) as u64,
            "total_bytes_served": (total_all_bytes_served / n) as u64,
            "retransmitted_bytes": (total_retransmitted_bytes / n) as u64,
            "storage_bitmap_flushes": (total_storage_bitmap_flushes / n) as u64,
        }),
        ..BenchOutput::measured(scenario, iters, total_ns)
    })
}

// The task list supplies file names and queue rows. Seed it directly so a
// background refresh from an empty database cannot clear the measured views.
fn populated_tui(count: usize) -> (TuiApp, Vec<TransferId>) {
    let mut app = TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Mono),
    );
    let mut tasks = Vec::with_capacity(count);
    let mut history = Vec::with_capacity(count);
    let mut ids = Vec::with_capacity(count);
    for idx in 0..count {
        let mut task =
            TransferTask::new(default_ns(), TransferKind::Download, 64 << 20, idx as i64);
        task.destination = Some(PathBuf::from(format!(
            "/downloads/测试_media_{idx:03}_clip.mp4"
        )));
        task.state = TransferState::Running;
        ids.push(task.id);
        tasks.push(task);
        history.push(TransferHistoryEntry {
            id: idx as i64 + 1,
            task_id: TransferId::new(),
            namespace: default_ns(),
            kind: TransferKind::Download,
            final_state: TransferState::Completed,
            destination: Some(PathBuf::from(format!("/downloads/测试_saved_{idx:03}.mp4"))),
            total_bytes: 64 << 20,
            duration_ms: 1200,
            completed_at_ms: 1_699_999_999_999 - idx as i64,
            error_summary: None,
        });
    }
    app.apply_worker_update(WorkerUpdate::TasksLoaded {
        namespace: default_ns(),
        tasks,
    });
    app.apply_worker_update(WorkerUpdate::HistoryLoaded {
        namespace: default_ns(),
        history,
    });
    (app, ids)
}

pub(super) fn run_tui_burst(
    scenario: &str,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    const NUM_TASKS: usize = 100;
    const PROGRESS_EVENTS: usize = 10_000;
    const FRAMES: usize = 200;

    let (mut app, task_ids) = populated_tui(NUM_TASKS);
    let mut terminal = Terminal::new(TestBackend::new(160, 48))?;

    let mut frame_ns_samples: Vec<f64> = Vec::with_capacity(FRAMES * iters);
    let mut events_delivered = 0usize;

    let start = Instant::now();
    for iter_idx in 0..iters {
        let iter_base_ms = 1_700_000_000_000 + (iter_idx as i64) * (PROGRESS_EVENTS as i64 + 1);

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
                        updated_at_ms: iter_base_ms + 1 + global as i64,
                    }),
                )));
                events_delivered += 1;
            }
            app.active_view = views[f_idx % views.len()];
            app.on_tick();
            let ft0 = Instant::now();
            terminal.draw(|f| render(f, &mut app))?;
            frame_ns_samples.push(ft0.elapsed().as_nanos() as f64);
        }
    }
    let elapsed = start.elapsed();

    frame_ns_samples.sort_by(|a, b| a.total_cmp(b));
    // Interpolate the same way as the report across all measured runs.
    let percentile_ms = |quantile: f64| {
        let index = (frame_ns_samples.len() - 1) as f64 * quantile;
        let lower = frame_ns_samples[index.floor() as usize];
        let upper = frame_ns_samples[index.ceil() as usize];
        (lower + index.fract() * (upper - lower)) / 1e6
    };
    let max_frame_ms = frame_ns_samples.last().copied().unwrap_or(0.0) / 1e6;

    Ok(BenchOutput {
        bytes_per_op: 0,
        ops_per_iter: (PROGRESS_EVENTS + FRAMES) as u64,
        extra: serde_json::json!({
            "tasks": NUM_TASKS,
            "history_entries": app.transfers.history.len(),
            "events_delivered": events_delivered,
            "frames": frame_ns_samples.len(),
            "frame_ns_samples": frame_ns_samples,
            "frame_median_ms": percentile_ms(0.5),
            "frame_p95_ms": percentile_ms(0.95),
            "frame_max_ms": max_frame_ms,
        }),
        ..BenchOutput::measured(scenario, iters, elapsed.as_nanos())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_draws_named_transfers_queue_and_history() {
        let (mut app, _) = populated_tui(100);
        assert_eq!(app.filtered_active_transfers().len(), 100);
        assert_eq!(app.transfers.persisted_tasks.len(), 100);
        assert_eq!(app.transfers.history.len(), 100);
        let mut terminal = Terminal::new(TestBackend::new(160, 48)).expect("test terminal");
        for view in [TuiView::Transfers, TuiView::Queue, TuiView::History] {
            app.active_view = view;
            terminal
                .draw(|frame| render(frame, &mut app))
                .expect("draw");
            assert!(
                terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .any(|cell| cell.symbol() == "测"),
                "{view:?} must display a file name",
            );
        }
    }
}
