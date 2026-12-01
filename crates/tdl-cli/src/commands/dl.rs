use std::io::{self, ErrorKind, Write};
#[cfg(feature = "serve")]
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use serde::Serialize;
use tdl_core::{AppConfig, format_binary_bytes};
#[cfg(feature = "serve")]
use tdl_engine::CancelToken;
use tdl_engine::{DownloadOptions, DownloadSummary};
#[cfg(feature = "serve")]
use tdl_serve::{ServeConfig, start_serve_session};

use crate::cli::DownloadArgs;
use crate::commands::run_with_inline_progress;
#[cfg(feature = "serve")]
use crate::commands::{
    cancel_error, interrupted_signal, run_cancellable, shutdown_after_run, spawn_cancel_watcher,
};
#[cfg(feature = "serve")]
use crate::config::{BootstrapPreset, BootstrappedEngine, SIGNAL_SHUTDOWN_TIMEOUT, bootstrap};
use crate::exit_code::{CliError, CliExit};
use crate::output::OutputConfig;
#[cfg(feature = "serve")]
use crate::output::write_stdout_line;
use crate::style::{Ink, Outcome, Paint, count, nonzero};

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

    let summary = run_with_inline_progress(app, output, sig_num, |engine, boot_app, cancel| {
        let opts = DownloadOptions {
            namespace: boot_app.namespace,
            dir: args.dir,
            template: boot_app.dl_template,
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
        async move { engine.submit_download(opts, cancel).await }
    })
    .await?;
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
    } else {
        let paint = Paint::stdout(&output);
        let failed = json_summary.failed.len();
        let outcome = if failed == 0 && !json_summary.completed.is_empty() {
            Outcome::Ok
        } else {
            Outcome::Partial
        };
        write_out_line(
            stdout,
            &paint.receipt(
                outcome,
                &format!("Downloaded {}", count(json_summary.completed.len(), "file")),
                &[
                    nonzero(json_summary.completed.len(), |_| {
                        format_binary_bytes(
                            json_summary.completed.iter().map(|c| c.total_bytes).sum(),
                        )
                    }),
                    nonzero(json_summary.skipped_existing, |n| {
                        format!("{n} already downloaded")
                    }),
                    nonzero(json_summary.skipped_filtered, |n| {
                        format!("{n} filtered out")
                    }),
                    nonzero(json_summary.skipped_deleted, |n| {
                        format!("{n} deleted in Telegram")
                    }),
                    nonzero(failed, |n| format!("{n} failed")),
                ],
            ),
        )?;
        if failed > 0 {
            let paint = Paint::stderr(&output);
            write_err_line(
                stderr,
                &format!(
                    "{} {} failed:",
                    paint.ink("error:", Ink::Err),
                    count(failed, "download")
                ),
            )?;
            for item in &json_summary.failed {
                write_err_line(
                    stderr,
                    &format!(
                        "  {} {}  {}",
                        paint.ink(if paint.color { "✗" } else { "-" }, Ink::Err),
                        item.source,
                        paint.ink(&item.error, Ink::Dim)
                    ),
                )?;
            }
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
    let boot = bootstrap(app, BootstrapPreset::Transfer, &cancel, &local_sig).await?;
    let res = serve_until_cancelled(&boot, &args, &sources, output, &cancel, &local_sig).await;
    shutdown_after_run(boot, &local_sig, res).await
}

/// Starts the server for `sources`, prints where it listens, and serves until `cancel`
/// fires. Once started, the server is stopped on every path (within the signal budget
/// after a signal), so an active takeout session is always finished.
#[cfg(feature = "serve")]
async fn serve_until_cancelled(
    boot: &BootstrappedEngine,
    args: &DownloadArgs,
    sources: &[String],
    output: OutputConfig,
    cancel: &CancelToken,
    local_sig: &AtomicI32,
) -> Result<CliExit, CliError> {
    let session = run_cancellable(
        cancel,
        local_sig,
        boot.engine
            .prepare_serve_session(sources, args.takeout, cancel),
    )
    .await?;
    let serve_cfg = ServeConfig {
        bind_addr: SocketAddr::from(([127, 0, 0, 1], args.port)),
        allow_non_loopback: false,
        namespace: boot.app.namespace.clone(),
        ..ServeConfig::default()
    };
    let handle = start_serve_session(boot.engine.clone(), session, serve_cfg).await?;

    let res = async {
        if cancel.is_cancelled() {
            return Err(cancel_error(local_sig));
        }
        let base_url = handle.base_url();
        let token = handle.token().as_str().to_string();
        if output.json || output.jsonl {
            // One compact line in both modes, so scripts can read it before serving ends.
            let ready = ServeReadyJson {
                url: base_url,
                token,
                allowlist_count: handle.allowlist().list().await.len(),
            };
            let line = serde_json::to_string(&ready)
                .map_err(|e| CliError::General(format!("failed to serialize serve JSON: {e}")))?;
            write_stdout_line(&line)?;
        } else {
            write_stdout_line(&format!("Serving on {base_url}"))?;
            write_stdout_line(&format!("Authorization: Bearer {token}"))?;
        }
        cancel.cancelled().await;
        Ok(CliExit::Ok)
    }
    .await;

    let stopped = if interrupted_signal(local_sig).is_some() {
        tokio::time::timeout(SIGNAL_SHUTDOWN_TIMEOUT, handle.shutdown())
            .await
            .unwrap_or(Ok(()))
    } else {
        handle.shutdown().await
    };
    let exit = res?;
    stopped?;
    Ok(exit)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tdl_core::TransferId;
    use tdl_engine::KernelDownloadResult;

    use super::*;

    fn sample_partial_summary() -> DownloadSummary {
        sample_partial_summary_with(TransferId::new())
    }

    fn sample_partial_summary_with(task_id: TransferId) -> DownloadSummary {
        DownloadSummary {
            completed: vec![KernelDownloadResult {
                task_id,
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

    /// `--json` is the pretty summary and a newline; `--jsonl` is one compact line per
    /// completed file, then the compact summary.
    #[test]
    fn json_and_jsonl_summaries_keep_their_exact_bytes() {
        let summary = sample_partial_summary();
        let task_id = summary.completed[0].task_id;
        let render = |json: bool, jsonl: bool| {
            let mut stdout = Vec::new();
            render_dl_summary_to(
                sample_partial_summary_with(task_id),
                OutputConfig::detect_with(json, jsonl, true, false, false, |_| None),
                &mut stdout,
                &mut Vec::new(),
            )
            .expect("render");
            String::from_utf8(stdout).expect("utf8")
        };
        let item = format!(
            r#"{{"task_id":"{task_id}","destination":"downloads/2001_10_ok.bin","total_bytes":4096,"resumed_bytes":0}}"#
        );
        let failed = r#"[{"source":"2001/20","error":"item not found: LOCATION_INVALID"}]"#;
        assert_eq!(
            render(false, true),
            format!(
                "{item}\n{{\"completed\":[{item}],\"skipped_existing\":1,\"skipped_filtered\":0,\"skipped_deleted\":0,\"deleted_ids\":[],\"failed\":{failed}}}\n"
            )
        );
        assert_eq!(
            render(true, false),
            format!(
                "{{\n  \"completed\": [\n    {{\n      \"task_id\": \"{task_id}\",\n      \"destination\": \"downloads/2001_10_ok.bin\",\n      \"total_bytes\": 4096,\n      \"resumed_bytes\": 0\n    }}\n  ],\n  \"skipped_existing\": 1,\n  \"skipped_filtered\": 0,\n  \"skipped_deleted\": 0,\n  \"deleted_ids\": [],\n  \"failed\": [\n    {{\n      \"source\": \"2001/20\",\n      \"error\": \"item not found: LOCATION_INVALID\"\n    }}\n  ]\n}}\n"
            )
        );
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
        assert!(out_str.contains("Downloaded 1 file"));
        assert!(out_str.contains("1 failed"));
        assert!(err_str.contains("error: 1 download failed"));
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
        assert_eq!(out_str.trim(), "Downloaded 1 file · 1.00 KB");
    }
}
