use std::path::PathBuf;

use tdl_core::text::display_width;
use tdl_core::{Namespace, TransferId, TransferKind, TransferState};
use tdl_engine::{DcPoolTelemetry, EngineEvent, TaskProgressSnapshot};

use tdl_cli::{
    InlineArea, InlineProgressState, InlineRenderOptions, clamp_inline_area, format_buffer_lines,
    render_inline_to_buffer,
};

fn sample_task(
    id: TransferId,
    name: &str,
    done: u64,
    total: u64,
    rate: u64,
) -> (EngineEvent, EngineEvent) {
    let added = EngineEvent::TaskAdded {
        task_id: id,
        namespace: Namespace::default(),
        kind: TransferKind::Download,
        total_bytes: total,
        destination: Some(PathBuf::from(format!("/tmp/{name}"))),
    };
    let prog = EngineEvent::TransferProgress(TaskProgressSnapshot {
        task_id: id,
        namespace: Namespace::default(),
        kind: TransferKind::Download,
        state: TransferState::Running,
        bytes_done: done,
        total_bytes: total,
        chunks_done: done / 1024,
        total_chunks: (total / 1024).max(1),
        bytes_per_sec: rate,
        eta_seconds: Some(12),
        active_workers: 2,
        target_workers: 4,
        updated_at_ms: 1000,
    });
    (added, prog)
}

#[test]
fn narrow_terminal_clamping_and_cjk_truncation_never_underflow_or_split() {
    let mut state = InlineProgressState::default();
    let tid = TransferId::new();
    let (added, prog) = sample_task(
        tid,
        "中文文件_日本語_進度條_👨‍👩‍👧‍👦_report.mp4",
        512 * 1024,
        1024 * 1024,
        256 * 1024,
    );
    state.apply_event(added, false);
    state.apply_event(prog, false);

    for (cols, rows) in [(1, 1), (10, 4), (20, 12), (30, 12), (50, 16)] {
        let area = clamp_inline_area(cols, rows);
        assert!(area.width >= 1);
        assert!(area.height >= 1 && area.height <= 8);

        let opts = InlineRenderOptions {
            color: false,
            debug: false,
            disable_progress_ps: true,
        };
        let buf = render_inline_to_buffer(&state, area, &opts);
        let lines = format_buffer_lines(&buf, false);
        assert!(!lines.is_empty() && lines.len() <= 8);
        for line in &lines {
            assert!(
                display_width(line) <= area.width as usize,
                "line {line:?} exceeded width {} at cols={cols}",
                area.width
            );
            assert!(!line.contains('\u{FFFD}'));
            assert!(!line.contains('\x1b'));
        }
    }
}

#[test]
fn high_concurrency_20_tasks_bounded_with_overflow_summary() {
    let mut state = InlineProgressState::default();
    for i in 0..20 {
        let tid = TransferId::new();
        let (added, prog) = sample_task(
            tid,
            &format!("batch_{i:02}.bin"),
            64 * 1024,
            256 * 1024,
            128 * 1024,
        );
        state.apply_event(added, false);
        state.apply_event(prog, false);
    }

    let area = clamp_inline_area(90, 28);
    let opts = InlineRenderOptions {
        color: true,
        debug: false,
        disable_progress_ps: false,
    };
    let buf = render_inline_to_buffer(&state, area, &opts);
    let lines = format_buffer_lines(&buf, false);
    assert!(lines.len() <= 8, "expected <= 8 lines, got {}", lines.len());
    assert!(
        lines.iter().any(|l| l.contains("more")),
        "expected overflow summary line in {lines:?}"
    );
}

#[test]
fn disable_progress_ps_and_normal_vs_debug_separation() {
    let mut state = InlineProgressState::default();
    let tid = TransferId::new();
    let (added, prog) = sample_task(tid, "sample.bin", 1024, 2048, 1024);
    state.apply_event(added, false);
    state.apply_event(prog, false);

    let area = InlineArea::new(100, 8);

    // Normal mode with --disable-progress-ps
    let normal_opts = InlineRenderOptions {
        color: false,
        debug: false,
        disable_progress_ps: true,
    };
    let normal_text =
        format_buffer_lines(&render_inline_to_buffer(&state, area, &normal_opts), false).join("\n");
    for forbidden in [
        "CPU:",
        "Memory:",
        "Goroutines:",
        "RSS:",
        "DEBUG",
        "TRACE",
        "upload.getFile",
    ] {
        assert!(
            !normal_text.contains(forbidden),
            "normal mode leaked {forbidden:?} in {normal_text:?}"
        );
    }

    // Diagnostic mode (--debug)
    let mut diag_state = InlineProgressState::default();
    let (added2, prog2) = sample_task(TransferId::new(), "sample.bin", 1024, 2048, 1024);
    diag_state.apply_event(added2, true);
    diag_state.apply_event(prog2, true);

    let diag_opts = InlineRenderOptions {
        color: false,
        debug: true,
        disable_progress_ps: true,
    };
    let diag_text = format_buffer_lines(
        &render_inline_to_buffer(&diag_state, area, &diag_opts),
        false,
    )
    .join("\n")
    .to_ascii_lowercase();
    assert!(
        diag_text.contains("debug") && diag_text.contains("chunk") && diag_text.contains("workers"),
        "expected diagnostic details in {diag_text:?}"
    );
    assert!(
        !diag_text.contains("latency="),
        "fabricated latency must not appear in {diag_text:?}"
    );

    // Color mode emits SGR sequences and resets cleanly at EOL.
    let color_opts = InlineRenderOptions {
        color: true,
        debug: false,
        disable_progress_ps: true,
    };
    let colored = format_buffer_lines(&render_inline_to_buffer(&state, area, &color_opts), true);
    assert!(colored[0].contains("\x1b[") && colored[0].ends_with("\x1b[0m"));
    assert!(
        !colored
            .iter()
            .any(|l| l.contains("\x1b[90m") || l.contains("\x1b[4")),
        "no gray and no backgrounds: {colored:?}"
    );
}

#[test]
fn lagged_recovery_via_snapshot_updates_state() {
    let mut state = InlineProgressState::default();
    let tid = TransferId::new();
    let snap = TaskProgressSnapshot {
        task_id: tid,
        namespace: Namespace::default(),
        kind: TransferKind::Upload,
        state: TransferState::Completed,
        bytes_done: 4096,
        total_bytes: 4096,
        chunks_done: 4,
        total_chunks: 4,
        bytes_per_sec: 2048,
        eta_seconds: Some(0),
        active_workers: 0,
        target_workers: 4,
        updated_at_ms: 999,
    };
    let pool = DcPoolTelemetry {
        total_lanes: 3,
        ..Default::default()
    };

    state.reconcile_snapshot(vec![snap], pool);
    assert_eq!(state.tasks.len(), 1);
    assert_eq!(state.pool.total_lanes, 3);
    state.settled = true;
    assert_eq!(
        clamp_inline_area(80, 24).width,
        79,
        "the last column stays free"
    );
    let area = clamp_inline_area(80, 24);
    let buf = render_inline_to_buffer(
        &state,
        area,
        &InlineRenderOptions {
            color: false,
            debug: false,
            disable_progress_ps: true,
        },
    );
    let lines = format_buffer_lines(&buf, false);
    assert!(
        lines[0].starts_with("✓ 1/1") && lines[0].contains("100%"),
        "{lines:?}"
    );
}

#[test]
fn aggregate_bytes_clamp_overreported_task_to_its_total() {
    // One task over-reports bytes_done beyond total_bytes while a second task has made no
    // progress: the aggregate must clamp each task at its own total (50% here), not let the
    // over-reported bytes mask the unfinished one (which would read 100%).
    let mut state = InlineProgressState::default();
    let over = TransferId::new();
    let (added, prog) = sample_task(over, "over.bin", 2048, 1024, 1024);
    state.apply_event(added, false);
    state.apply_event(prog, false);
    let idle = TransferId::new();
    let (added, prog) = sample_task(idle, "idle.bin", 0, 1024, 0);
    state.apply_event(added, false);
    state.apply_event(prog, false);

    let area = InlineArea::new(100, 8);
    let opts = InlineRenderOptions {
        color: false,
        debug: false,
        disable_progress_ps: true,
    };
    let text = format_buffer_lines(&render_inline_to_buffer(&state, area, &opts), false).join("\n");
    let head = text.lines().next().expect("header line");
    assert!(
        head.contains(" 50%") || head.contains("  50%"),
        "expected aggregate 50% in header {head:?}"
    );
    assert!(
        !head.contains("100%"),
        "over-reported bytes must not mask the idle task: {head:?}"
    );
}

#[test]
fn settled_failed_renders_error_header_and_evicts_failed_rows_during_batch() {
    let mut state = InlineProgressState::default();
    let failed_id = TransferId::new();
    let (added, prog) = sample_task(failed_id, "broken.bin", 0, 2048, 0);
    state.apply_event(added, false);
    state.apply_event(prog, false);
    let running_id = TransferId::new();
    let (added, prog) = sample_task(running_id, "active.bin", 1024, 2048, 512);
    state.apply_event(added, false);
    state.apply_event(prog, false);

    // Transition first task to Failed while second task is still running.
    let log = state.apply_event(
        EngineEvent::TaskStateChanged {
            task_id: failed_id,
            from: Some(TransferState::Running),
            to: TransferState::Failed,
            reason: Some("network error".into()),
            at_ms: 2000,
        },
        false,
    );
    assert!(
        log.is_some(),
        "failed task should scroll into permanent log"
    );

    let area = InlineArea::new(90, 6);
    let opts = InlineRenderOptions {
        color: false,
        debug: false,
        disable_progress_ps: true,
    };
    let mid_lines = format_buffer_lines(&render_inline_to_buffer(&state, area, &opts), false);
    assert!(
        mid_lines.iter().any(|l| l.contains("active.bin")),
        "running task must remain visible: {mid_lines:?}"
    );
    assert!(
        !mid_lines.iter().any(|l| l.contains("broken.bin")),
        "already-failed task must not stay pinned in live viewport: {mid_lines:?}"
    );

    // Once the remaining task completes and the batch settles, header must show `✗`,
    // total bytes (not `0 B/s`), and no stray task/footer rows.
    state.apply_event(
        EngineEvent::TaskStateChanged {
            task_id: running_id,
            from: Some(TransferState::Running),
            to: TransferState::Completed,
            reason: None,
            at_ms: 3000,
        },
        false,
    );
    state.settled = true;
    let settled_lines = format_buffer_lines(&render_inline_to_buffer(&state, area, &opts), false);
    assert!(
        settled_lines[0].starts_with("✗ 1/2"),
        "expected error summary header, got {settled_lines:?}"
    );
    assert!(
        !settled_lines[0].contains("/s"),
        "settled summary should show total bytes, not rate: {settled_lines:?}"
    );
    assert!(
        settled_lines[1..].iter().all(|l| l.trim().is_empty()),
        "settled summary must not retain live task or footer rows: {settled_lines:?}"
    );
}

#[test]
fn settled_canceled_and_paused_render_accurate_status_without_stale_rate() {
    let area = InlineArea::new(90, 6);
    let opts = InlineRenderOptions {
        color: false,
        debug: true,
        disable_progress_ps: true,
    };

    // 1) Settled Canceled batch must show `⊘` (never green `✓`) and drop task/footer rows.
    let mut canceled = InlineProgressState::default();
    let cid = TransferId::new();
    let (added, prog) = sample_task(cid, "fwd.bin", 512, 2048, 1024);
    canceled.apply_event(added, true);
    canceled.apply_event(prog, true);
    canceled.apply_event(
        EngineEvent::TaskStateChanged {
            task_id: cid,
            from: Some(TransferState::Running),
            to: TransferState::Canceled,
            reason: Some("canceled".into()),
            at_ms: 2000,
        },
        true,
    );
    canceled.settled = true;
    let c_lines = format_buffer_lines(&render_inline_to_buffer(&canceled, area, &opts), false);
    assert!(
        c_lines[0].starts_with("⊘ 0/1"),
        "canceled batch must show ⊘, got {c_lines:?}"
    );
    assert!(
        c_lines[1..].iter().all(|l| l.trim().is_empty()),
        "settled canceled batch must clear rows and debug footer: {c_lines:?}"
    );

    // 2) Settled Paused batch must show `‖` (not a spinner), drop debug footer, and clear
    //    stale live rate and ETA from the paused task row.
    let mut paused = InlineProgressState::default();
    let pid = TransferId::new();
    let (added, prog) = sample_task(pid, "big.mp4", 1024, 2048, 4 * 1024 * 1024);
    paused.apply_event(added, true);
    paused.apply_event(prog, true);
    paused.apply_event(
        EngineEvent::TaskStateChanged {
            task_id: pid,
            from: Some(TransferState::Running),
            to: TransferState::Paused,
            reason: Some("paused".into()),
            at_ms: 2000,
        },
        true,
    );
    paused.settled = true;
    let p_lines = format_buffer_lines(&render_inline_to_buffer(&paused, area, &opts), false);
    assert!(
        p_lines[0].starts_with("‖ 0/1"),
        "paused batch must show ‖ header, got {p_lines:?}"
    );
    assert!(
        !p_lines[0].contains("/s"),
        "settled paused header must not show rate: {p_lines:?}"
    );
    let task_line = p_lines
        .iter()
        .find(|l| l.contains("big.mp4"))
        .expect("paused row stays visible");
    assert!(
        !task_line.contains("/s") && !task_line.contains("12s"),
        "paused task row must not show stale live speed or ETA: {task_line:?}"
    );
    assert!(
        !p_lines
            .iter()
            .any(|l| l.to_ascii_lowercase().contains("debug")),
        "settled paused batch must clear debug footer: {p_lines:?}"
    );
}
