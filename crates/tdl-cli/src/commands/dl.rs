use std::io::{self, ErrorKind, Write};
#[cfg(feature = "serve")]
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicI32;
#[cfg(feature = "serve")]
use std::time::Duration;

use serde::Serialize;
use tdl_core::AppConfig;
use tdl_engine::CancelToken;
#[cfg(feature = "serve")]
use tdl_engine::EngineError;
use tdl_engine::{DownloadOptions, DownloadSummary};
#[cfg(feature = "serve")]
use tdl_serve::{ServeConfig, start_serve_session};

use crate::cli::DownloadArgs;
#[cfg(feature = "serve")]
use crate::commands::interrupted_signal;
use crate::commands::{run_cancellable, shutdown_after_run, spawn_cancel_watcher};
#[cfg(feature = "serve")]
use crate::config::SIGNAL_SHUTDOWN_TIMEOUT;
use crate::config::{BootstrapMode, bootstrap_engine_cancellable};
use crate::exit_code::{CliError, CliExit};
use crate::output::OutputConfig;
#[cfg(feature = "serve")]
use crate::output::write_stdout_line;
use crate::progress::{InlineProgressTask, InlineRenderOptions};

#[derive(Debug, Serialize)]
struct DlItemJson {
    task_id: String,
    destination: String,
    total_bytes: u64,
    resumed_bytes: u64,
}

#[derive(Debug, Serialize)]
struct DlFailedJson {
    source: String,
    error: String,
}

#[derive(Debug, Serialize)]
struct DlSummaryJson {
    completed: Vec<DlItemJson>,
    skipped_existing: usize,
    skipped_filtered: usize,
    skipped_deleted: usize,
    deleted_ids: Vec<String>,
    failed: Vec<DlFailedJson>,
}

#[cfg(feature = "serve")]
#[derive(Debug, Serialize)]
struct ServeReadyJson {
    url: String,
    token: String,
    allowlist_count: usize,
}

pub async fn run(
    args: DownloadArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let mut sources = args.urls.clone();
    for f in &args.files {
        sources.push(f.display().to_string());
    }
    if sources.is_empty() {
        return Err(CliError::Usage("no urls or files provided".to_string()));
    }

    #[cfg(feature = "serve")]
    if args.serve {
        return run_serve(args, sources, app, output, sig_num).await;
    }

    let cancel = CancelToken::new();
    let local_sig = spawn_cancel_watcher(cancel.clone(), sig_num);
    let boot = bootstrap_engine_cancellable(
        app.clone(),
        BootstrapMode::RequireAuth,
        false,
        &cancel,
        &local_sig,
    )
    .await?;

    let progress = InlineProgressTask::spawn(
        boot.engine.clone(),
        output,
        InlineRenderOptions {
            color: output.color_stderr(),
            debug: boot.app.debug,
            disable_progress_ps: boot.app.disable_progress_ps,
        },
    );

    let opts = DownloadOptions {
        namespace: boot.app.namespace.clone(),
        dir: args.dir,
        template: boot.app.dl_template.clone(),
        sources,
        include_exts: args.include,
        exclude_exts: args.exclude,
        mime_filters: args.mime,
        min_size: args.min_size,
        max_size: args.max_size,
        rewrite_ext: args.rewrite_ext,
        skip_same: args.skip_same,
        desc: args.desc,
        takeout: args.takeout,
        group: args.group,
        continue_resume: args.continue_resume,
        restart: args.restart,
        overwrite: args.overwrite,
    };

    let res = run_cancellable(
        &cancel,
        &local_sig,
        boot.engine.submit_download(opts, cancel.clone()),
    )
    .await;
    progress.finish().await;
    let summary = shutdown_after_run(boot, &local_sig, res).await?;
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    render_dl_summary_to(summary, output, &mut stdout, &mut stderr)
}

fn write_out_line<W: Write>(writer: &mut W, line: &str) -> Result<(), CliError> {
    let mut buf = String::with_capacity(line.len() + 1);
    buf.push_str(line);
    buf.push('\n');
    match writer
        .write_all(buf.as_bytes())
        .and_then(|()| writer.flush())
    {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Err(CliError::BrokenPipe),
        Err(e) => Err(CliError::Io(e)),
    }
}

fn write_err_line<W: Write>(writer: &mut W, line: &str) -> Result<(), CliError> {
    match writer
        .write_all(line.as_bytes())
        .and_then(|()| writer.write_all(b"\n"))
        .and_then(|()| writer.flush())
    {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(CliError::Io(e)),
    }
}

fn render_dl_summary_to<W1: Write, W2: Write>(
    summary: DownloadSummary,
    output: OutputConfig,
    stdout: &mut W1,
    stderr: &mut W2,
) -> Result<CliExit, CliError> {
    let json_summary = DlSummaryJson {
        completed: summary
            .completed
            .iter()
            .map(|c| DlItemJson {
                task_id: c.task_id.to_string(),
                destination: c.destination.display().to_string(),
                total_bytes: c.total_bytes,
                resumed_bytes: c.resumed_bytes,
            })
            .collect(),
        skipped_existing: summary.skipped_existing,
        skipped_filtered: summary.skipped_filtered,
        skipped_deleted: summary.skipped_deleted,
        deleted_ids: summary.deleted_ids,
        failed: summary
            .failed
            .iter()
            .map(|(source, error)| DlFailedJson {
                source: source.clone(),
                error: error.clone(),
            })
            .collect(),
    };

    if output.json {
        let json = serde_json::to_string_pretty(&json_summary)
            .map_err(|e| CliError::General(format!("failed to serialize JSON output: {e}")))?;
        write_out_line(stdout, &json)?;
    } else if output.jsonl {
        for item in &json_summary.completed {
            let line = serde_json::to_string(item)
                .map_err(|e| CliError::General(format!("failed to serialize JSONL output: {e}")))?;
            write_out_line(stdout, &line)?;
        }
        let line = serde_json::to_string(&json_summary)
            .map_err(|e| CliError::General(format!("failed to serialize JSONL output: {e}")))?;
        write_out_line(stdout, &line)?;
    } else if json_summary.failed.is_empty() {
        write_out_line(
            stdout,
            &format!(
                "Downloaded {} file(s) (skipped_existing={}, skipped_filtered={}, skipped_deleted={})",
                json_summary.completed.len(),
                json_summary.skipped_existing,
                json_summary.skipped_filtered,
                json_summary.skipped_deleted
            ),
        )?;
    } else {
        write_out_line(
            stdout,
            &format!(
                "Downloaded {} file(s) (skipped_existing={}, skipped_filtered={}, skipped_deleted={}, failed={})",
                json_summary.completed.len(),
                json_summary.skipped_existing,
                json_summary.skipped_filtered,
                json_summary.skipped_deleted,
                json_summary.failed.len()
            ),
        )?;
        write_err_line(
            stderr,
            &format!("error: {} download(s) failed:", json_summary.failed.len()),
        )?;
        for failed in &json_summary.failed {
            write_err_line(stderr, &format!("  - {}: {}", failed.source, failed.error))?;
        }
    }

    if json_summary.failed.is_empty() {
        Ok(CliExit::Ok)
    } else {
        Ok(CliExit::General)
    }
}

#[cfg(feature = "serve")]
async fn run_serve(
    args: DownloadArgs,
    sources: Vec<String>,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let cancel = CancelToken::new();
    let local_sig = spawn_cancel_watcher(cancel.clone(), sig_num);
    let boot = bootstrap_engine_cancellable(
        app.clone(),
        BootstrapMode::RequireAuth,
        false,
        &cancel,
        &local_sig,
    )
    .await?;

    let session = match run_cancellable(
        &cancel,
        &local_sig,
        boot.engine
            .prepare_serve_session(&sources, args.takeout, &cancel),
    )
    .await
    {
        Ok(s) => s,
        Err(err) => {
            if let Some(sig) = interrupted_signal(&local_sig) {
                let _ = boot.shutdown_bounded(SIGNAL_SHUTDOWN_TIMEOUT).await;
                return Err(match err {
                    CliError::Signal(s) => CliError::Signal(s),
                    _ => CliError::Signal(sig),
                });
            }
            let _ = boot.shutdown().await;
            return Err(err);
        }
    };

    let serve_cfg = ServeConfig {
        bind_addr: SocketAddr::from(([127, 0, 0, 1], args.port)),
        allow_non_loopback: false,
        namespace: boot.app.namespace.clone(),
        ..ServeConfig::default()
    };

    let serve_handle = match start_serve_session(boot.engine.clone(), session, serve_cfg).await {
        Ok(h) => h,
        Err(e) => {
            if let Some(sig) = interrupted_signal(&local_sig) {
                let _ = boot.shutdown_bounded(SIGNAL_SHUTDOWN_TIMEOUT).await;
                return Err(CliError::Signal(sig));
            }
            let _ = boot.shutdown().await;
            return Err(CliError::Serve(e));
        }
    };

    if cancel.is_cancelled() {
        if let Some(sig) = interrupted_signal(&local_sig) {
            let _ = tokio::time::timeout(Duration::from_millis(400), serve_handle.shutdown()).await;
            let _ = boot.shutdown_bounded(Duration::from_millis(400)).await;
            return Err(CliError::Signal(sig));
        }
        let _ = serve_handle.shutdown().await;
        let _ = boot.shutdown().await;
        return Err(CliError::Engine(EngineError::Canceled));
    }

    let base_url = serve_handle.base_url();
    let token = serve_handle.token().as_str().to_string();
    let allowlist_count = serve_handle.allowlist().list().await.len();

    if output.json || output.jsonl {
        let ready = ServeReadyJson {
            url: base_url,
            token,
            allowlist_count,
        };
        let line = serde_json::to_string(&ready)
            .map_err(|e| CliError::General(format!("failed to serialize serve JSON: {e}")))?;
        write_stdout_line(&line)?;
    } else {
        write_stdout_line(&format!("Serving on {base_url}"))?;
        write_stdout_line(&format!("Authorization: Bearer {token}"))?;
    }

    cancel.cancelled().await;
    if interrupted_signal(&local_sig).is_some() {
        let stop_res =
            tokio::time::timeout(Duration::from_millis(400), serve_handle.shutdown()).await;
        let engine_res = boot.shutdown_bounded(Duration::from_millis(400)).await;
        if let Ok(res) = stop_res {
            res?;
        }
        engine_res?;
    } else {
        let stop_res = serve_handle.shutdown().await;
        let engine_res = boot.shutdown().await;
        stop_res?;
        engine_res?;
    }
    Ok(CliExit::Ok)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tdl_core::TransferId;
    use tdl_engine::KernelDownloadResult;

    use super::*;

    fn sample_partial_summary() -> DownloadSummary {
        DownloadSummary {
            completed: vec![KernelDownloadResult {
                task_id: TransferId::new(),
                destination: PathBuf::from("downloads/2001_10_ok.bin"),
                total_bytes: 4096,
                resumed_bytes: 0,
                mtime: None,
            }],
            skipped_existing: 1,
            skipped_filtered: 0,
            skipped_deleted: 0,
            deleted_ids: Vec::new(),
            failed: vec![(
                "2001/20".to_string(),
                "item not found: LOCATION_INVALID".to_string(),
            )],
        }
    }

    #[test]
    fn partial_failure_json_jsonl_and_text_modes_return_exit_general() {
        // 1. --json mode emits DlSummaryJson with completed + failed on stdout and returns General (1)
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let exit = render_dl_summary_to(
            sample_partial_summary(),
            OutputConfig::detect_with(true, false, true, false, false, |_| None),
            &mut stdout,
            &mut stderr,
        )
        .expect("render json");
        assert_eq!(exit, CliExit::General);
        assert!(stderr.is_empty(), "json mode should keep stderr clean");
        let parsed: serde_json::Value = serde_json::from_slice(&stdout).expect("valid pretty json");
        assert_eq!(parsed["completed"].as_array().map(Vec::len), Some(1));
        assert_eq!(parsed["failed"].as_array().map(Vec::len), Some(1));
        assert_eq!(parsed["failed"][0]["source"], "2001/20");
        assert_eq!(
            parsed["failed"][0]["error"],
            "item not found: LOCATION_INVALID"
        );

        // 2. --jsonl mode emits item line + summary line with failed and returns General (1)
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let exit = render_dl_summary_to(
            sample_partial_summary(),
            OutputConfig::detect_with(false, true, true, false, false, |_| None),
            &mut stdout,
            &mut stderr,
        )
        .expect("render jsonl");
        assert_eq!(exit, CliExit::General);
        assert!(stderr.is_empty(), "jsonl mode should keep stderr clean");
        let text = String::from_utf8(stdout).expect("utf8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let sum_val: serde_json::Value =
            serde_json::from_str(lines[1]).expect("valid jsonl summary");
        assert_eq!(sum_val["completed"].as_array().map(Vec::len), Some(1));
        assert_eq!(sum_val["failed"].as_array().map(Vec::len), Some(1));
        assert_eq!(sum_val["failed"][0]["source"], "2001/20");

        // 3. Human/text mode prints summary on stdout, failed details on stderr, and returns General (1)
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let exit = render_dl_summary_to(
            sample_partial_summary(),
            OutputConfig::detect_with(false, false, true, false, false, |_| None),
            &mut stdout,
            &mut stderr,
        )
        .expect("render text");
        assert_eq!(exit, CliExit::General);
        let out_str = String::from_utf8(stdout).expect("utf8");
        let err_str = String::from_utf8(stderr).expect("utf8");
        assert!(out_str.contains("Downloaded 1 file(s)"));
        assert!(out_str.contains("failed=1"));
        assert!(err_str.contains("1 download(s) failed"));
        assert!(err_str.contains("2001/20"));
        assert!(err_str.contains("LOCATION_INVALID"));
    }

    #[test]
    fn clean_download_summary_returns_exit_ok_with_empty_stderr() {
        let summary = DownloadSummary {
            completed: vec![KernelDownloadResult {
                task_id: TransferId::new(),
                destination: PathBuf::from("downloads/2001_10_ok.bin"),
                total_bytes: 1024,
                resumed_bytes: 0,
                mtime: None,
            }],
            ..Default::default()
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let exit = render_dl_summary_to(
            summary,
            OutputConfig::detect_with(false, false, true, false, false, |_| None),
            &mut stdout,
            &mut stderr,
        )
        .expect("render ok");
        assert_eq!(exit, CliExit::Ok);
        assert!(stderr.is_empty());
        let out_str = String::from_utf8(stdout).expect("utf8");
        assert_eq!(
            out_str.trim(),
            "Downloaded 1 file(s) (skipped_existing=0, skipped_filtered=0, skipped_deleted=0)"
        );
    }
}
