use std::io::{self, Write};
#[cfg(feature = "serve")]
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicI32;
use std::time::Duration;

use schemars::JsonSchema;
use serde::Serialize;
use tdl_core::{AppConfig, format_binary_bytes};
#[cfg(feature = "serve")]
use tdl_engine::EngineHandle;
use tdl_engine::{
    CancelToken, DownloadOptions, DownloadSummary, DownloadedItem, EngineError, TransferPlan,
};
#[cfg(feature = "serve")]
use tdl_serve::{ServeConfig, ServeTimeouts, start_serve_session};

#[cfg(feature = "serve")]
use crate::cancel::interrupted_signal;
use crate::cancel::{OnCancel, cancel_error, spawn_cancel_watcher};
use crate::cli::DownloadArgs;
#[cfg(feature = "serve")]
use crate::commands::run_session;
use crate::commands::{run_bootstrapped, run_with_inline_progress};
use crate::config::BootstrapPreset;
#[cfg(feature = "serve")]
use crate::config::SIGNAL_SHUTDOWN_TIMEOUT;
use crate::exit_code::{CliError, CliExit, retry_after};
use crate::output::{
    OutputConfig, write_diag_line, write_json, write_json_to, write_line, write_stdout_line,
};
use crate::style::{Ink, Outcome, Paint, count, nonzero};

#[derive(Debug, Serialize, JsonSchema)]
struct DlFailedJson {
    source: String,
    error: String,
    code: &'static str,
    retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after: Option<u64>,
}

impl From<(String, EngineError)> for DlFailedJson {
    fn from((source, err): (String, EngineError)) -> Self {
        let error = err.to_string();
        let retryable = err.is_retryable();
        let retry_after = retry_after(&err);
        let err = CliError::from(err);
        Self {
            source,
            error,
            code: err.machine_code(err.exit_code(None)),
            retryable,
            retry_after,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct DlSummaryJson {
    completed: Vec<DownloadedItem>,
    skipped_existing: usize,
    skipped_filtered: usize,
    skipped_deleted: usize,
    deleted_ids: Vec<String>,
    failed: Vec<DlFailedJson>,
    incomplete: bool,
}

#[cfg(feature = "serve")]
#[derive(Debug, Serialize)]
struct ServeReadyJson {
    url: String,
    token: String,
    allowlist_count: usize,
}

pub(super) async fn run(
    args: DownloadArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let mut sources = args.urls.clone();
    for f in &args.files {
        // Absolute so the source parser can never classify an explicit file as a
        // link/@peer, without requiring the file to exist (canonicalize would).
        let path = std::path::absolute(f)?;
        sources.push(
            path.into_os_string()
                .into_string()
                .map_err(|_| CliError::Usage("export file path must be valid UTF-8".into()))?,
        );
    }
    if sources.is_empty() && args.chat.is_none() {
        return Err(CliError::Usage(
            "choose what to download with --url, --file or --chat".to_string(),
        ));
    }

    #[cfg(feature = "serve")]
    if args.serve {
        return run_serve(args, sources, app, output, sig_num).await;
    }

    let opts = DownloadOptions {
        namespace: app.namespace.clone(),
        dir: args.dir,
        template: app.dl_template.clone(),
        sources,
        chat: args.chat,
        topic: args.topic,
        incremental: args.incremental,
        include_exts: args.ext_filter.include,
        exclude_exts: args.ext_filter.exclude,
        mime_filters: args.mime,
        min_size: args.min_size,
        max_size: args.max_size,
        video_quality: args.video_quality,
        rewrite_ext: args.rewrite_ext,
        skip_same: args.skip_same,
        desc: args.desc,
        takeout: args.takeout,
        group: args.group,
        continue_resume: args.continue_resume,
        restart: args.restart,
        overwrite: args.overwrite,
        expected_plan: TransferPlan::load(args.expect_plan, "download").await?,
    };

    if args.dry_run {
        return preview(opts, app, output, sig_num, args.progress_jsonl).await;
    }

    match args.watch.map(Duration::from_secs) {
        Some(interval) => watch(opts, app, output, sig_num, args.progress_jsonl, interval).await,
        None => transfer(opts, app, output, sig_num, args.progress_jsonl, None).await,
    }
}

/// Repeats an incremental download until a signal arrives or a run fails in a way that
/// trying again cannot fix. A file that fails is retried by the next run.
async fn watch(
    opts: DownloadOptions,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
    progress_jsonl: bool,
    interval: Duration,
) -> Result<CliExit, CliError> {
    let cancel = CancelToken::new();
    let (sig_num, _guard) = spawn_cancel_watcher(cancel.clone(), sig_num);
    loop {
        let run = transfer(
            opts.clone(),
            app.clone(),
            output,
            Arc::clone(&sig_num),
            progress_jsonl,
            Some(cancel.clone()),
        );
        match run.await {
            Err(CliError::Engine(err)) if err.is_retryable() => {
                super::write_warning(&output, progress_jsonl, &err.to_string())?;
            }
            result => {
                result?;
            }
        }
        tokio::select! {
            () = cancel.cancelled() => return Err(cancel_error(&sig_num)),
            () = tokio::time::sleep(interval) => {}
        }
    }
}

/// `watch_cancel` is the token of a `--watch` that repeats this download.
async fn transfer(
    opts: DownloadOptions,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
    progress_jsonl: bool,
    watch_cancel: Option<CancelToken>,
) -> Result<CliExit, CliError> {
    let watching = watch_cancel.is_some();
    let mut summary = DownloadSummary::default();
    let result = &mut summary;
    let outcome = run_with_inline_progress(
        app,
        output,
        sig_num,
        progress_jsonl,
        |engine, _boot_app, cancel| async move {
            // This run misses a signal that arrived before it started to listen.
            if let Some(watch_cancel) = watch_cancel {
                let cancel = cancel.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        () = watch_cancel.cancelled() => cancel.cancel(),
                        () = cancel.cancelled() => {}
                    }
                });
            }
            Box::pin(engine.submit_download_into(opts, cancel, result)).await
        },
    )
    .await;
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    // When every file of a finished run failed, the first error is returned as well.
    let only_files_failed = !summary.incomplete && !summary.failed.is_empty();
    if let Err(err) = outcome
        && !(watching && only_files_failed)
    {
        if (output.json || output.jsonl) && !summary.completed.is_empty() {
            // The reason the batch stopped matters more than a closed stdout.
            let _ = render_dl_summary_to(summary, output, &mut stdout, &mut stderr);
        }
        return Err(err);
    }
    if watching && summary.completed.is_empty() && summary.failed.is_empty() {
        return Ok(CliExit::Ok);
    }
    // Human progress already renders the engine notice.
    if progress_jsonl && let Some(warning) = summary.takeout_warning {
        super::write_warning(&output, true, warning)?;
    }
    render_dl_summary_to(summary, output, &mut stdout, &mut stderr)
}

async fn preview(
    opts: DownloadOptions,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
    progress_jsonl: bool,
) -> Result<CliExit, CliError> {
    let (items, summary) = run_bootstrapped(
        OnCancel::Drop,
        app,
        BootstrapPreset::Preview,
        sig_num,
        |engine, _, cancel| async move { Box::pin(engine.preview_download(opts, cancel)).await },
    )
    .await?;
    if let Some(warning) = summary.takeout_warning {
        super::write_warning(&output, progress_jsonl, warning)?;
    }
    if output.json || output.jsonl {
        write_json(&output, &summary.plan)?;
    } else {
        for item in &items {
            let size = item
                .total_bytes
                .map(format_binary_bytes)
                .unwrap_or_else(|| "unknown size".to_string());
            write_stdout_line(&tdl_core::text::sanitize_single_line(&format!(
                "dry-run: {}/{} -> {} ({size})",
                item.peer_id,
                item.message_id,
                item.destination.display()
            )))?;
        }
        write_stdout_line(&format!(
            "dry-run: {} to download, {} existing, {} filtered out, {} deleted, {} failed",
            items.len(),
            summary.skipped_existing,
            summary.skipped_filtered,
            summary.skipped_deleted,
            summary.failed.len()
        ))?;
        for (source, error) in &summary.failed {
            write_stdout_line(&tdl_core::text::sanitize_single_line(&format!(
                "dry-run failed: {source}: {error}"
            )))?;
        }
    }
    Ok(if summary.failed.is_empty() {
        CliExit::Ok
    } else {
        CliExit::General
    })
}

fn render_dl_summary_to<W1: Write, W2: Write>(
    summary: DownloadSummary,
    output: OutputConfig,
    stdout: &mut W1,
    stderr: &mut W2,
) -> Result<CliExit, CliError> {
    let has_failures = !summary.failed.is_empty();

    if output.json || output.jsonl {
        let json_summary = DlSummaryJson {
            completed: summary.completed,
            skipped_existing: summary.skipped_existing,
            skipped_filtered: summary.skipped_filtered,
            skipped_deleted: summary.skipped_deleted,
            deleted_ids: summary.deleted_ids,
            failed: summary.failed.into_iter().map(Into::into).collect(),
            incomplete: summary.incomplete,
        };
        if output.jsonl {
            for item in &json_summary.completed {
                write_json_to(stdout, &output, item)?;
            }
        }
        write_json_to(stdout, &output, &json_summary)?;
    } else {
        let paint = Paint::stdout(&output);
        let failed = summary.failed.len();
        let outcome = if failed == 0 && !summary.completed.is_empty() {
            Outcome::Ok
        } else {
            Outcome::Partial
        };
        write_line(
            stdout,
            &paint.receipt(
                outcome,
                &format!("Downloaded {}", count(summary.completed.len(), "file")),
                &[
                    nonzero(summary.completed.len(), |_| {
                        format_binary_bytes(summary.completed.iter().map(|c| c.total_bytes).sum())
                    }),
                    nonzero(summary.skipped_existing, |n| {
                        format!("{n} already downloaded")
                    }),
                    nonzero(summary.skipped_filtered, |n| format!("{n} filtered out")),
                    nonzero(summary.skipped_deleted, |n| {
                        format!("{n} deleted in Telegram")
                    }),
                    nonzero(failed, |n| format!("{n} failed")),
                ],
            ),
        )?;
        if failed > 0 {
            let paint = Paint::stderr(&output);
            write_diag_line(
                stderr,
                &format!(
                    "{} {} failed:",
                    paint.ink("error:", Ink::Err),
                    count(failed, "download")
                ),
            )?;
            for (source, error) in &summary.failed {
                let clean_source = tdl_core::text::sanitize_single_line(source);
                let clean_error = tdl_core::text::sanitize_single_line(&error.to_string());
                write_diag_line(
                    stderr,
                    &format!(
                        "  {} {}  {}",
                        paint.ink(if paint.color { "✗" } else { "-" }, Ink::Err),
                        clean_source,
                        paint.ink(&clean_error, Ink::Dim)
                    ),
                )?;
            }
        }
    }

    if !has_failures {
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
    run_session(
        app,
        BootstrapPreset::Transfer,
        sig_num,
        |engine, boot_app, cancel, local_sig| async move {
            serve_until_cancelled(
                &engine, &boot_app, &args, &sources, output, &cancel, &local_sig,
            )
            .await
        },
    )
    .await
}

/// Starts the server for `sources`, prints where it listens, and serves until `cancel`
/// fires. Once started, the server is stopped on every path (within the signal budget
/// after a signal), so an active takeout session is always finished.
#[cfg(feature = "serve")]
async fn serve_until_cancelled(
    engine: &EngineHandle,
    app: &AppConfig,
    args: &DownloadArgs,
    sources: &[String],
    output: OutputConfig,
    cancel: &CancelToken,
    local_sig: &AtomicI32,
) -> Result<CliExit, CliError> {
    let session = OnCancel::Drain
        .run(
            cancel,
            local_sig,
            engine.prepare_serve_session(sources, args.takeout, cancel),
        )
        .await?;
    let serve_cfg = ServeConfig {
        bind_addr: SocketAddr::from(([127, 0, 0, 1], args.port)),
        allow_non_loopback: false,
        namespace: app.namespace.clone(),
        // `ServeHandle::shutdown` runs two grace phases (connection drain + in-flight stream
        // drain) before finishing any active `TakeoutLease`; keep both inside
        // `SIGNAL_SHUTDOWN_TIMEOUT` (500ms) so SIGINT/SIGTERM completes clean teardown.
        timeouts: ServeTimeouts {
            shutdown_grace_timeout: Duration::from_millis(150),
            ..ServeTimeouts::default()
        },
        ..ServeConfig::default()
    };
    // The command token also interrupts the credential lock wait. Preserve
    // the signal even when that wait returns an I/O error on the same poll.
    let handle = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(cancel_error(local_sig)),
        result = start_serve_session(engine.clone(), session, serve_cfg) => result?,
    };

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
                allowlist_count: handle.allowlist().list().len(),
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
        let _ = tokio::time::timeout(SIGNAL_SHUTDOWN_TIMEOUT, handle.shutdown()).await;
        Ok(())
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

    use super::*;

    fn sample_partial_summary() -> DownloadSummary {
        sample_partial_summary_with(TransferId::new())
    }

    fn sample_partial_summary_with(task_id: TransferId) -> DownloadSummary {
        DownloadSummary {
            completed: vec![DownloadedItem {
                task_id,
                destination: PathBuf::from("downloads/2001_10_ok.bin"),
                total_bytes: 4096,
                resumed_bytes: 0,
                peer_kind: "channel",
                peer_id: 2001,
                message_id: 10,
            }],
            takeout_warning: None,
            skipped_existing: 1,
            skipped_filtered: 0,
            skipped_deleted: 0,
            deleted_ids: Vec::new(),
            failed: vec![(
                "2001/20".to_string(),
                EngineError::NotFound("LOCATION_INVALID".to_string()),
            )],
            ..Default::default()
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
            r#"{{"task_id":"{task_id}","destination":"downloads/2001_10_ok.bin","total_bytes":4096,"resumed_bytes":0,"peer_kind":"channel","peer_id":2001,"message_id":10}}"#
        );
        let failed = r#"[{"source":"2001/20","error":"not found: LOCATION_INVALID","code":"not_found","retryable":false}]"#;
        assert_eq!(
            render(false, true),
            format!(
                "{item}\n{{\"completed\":[{item}],\"skipped_existing\":1,\"skipped_filtered\":0,\"skipped_deleted\":0,\"deleted_ids\":[],\"failed\":{failed},\"incomplete\":false}}\n"
            )
        );
        assert_eq!(
            render(true, false),
            format!(
                "{{\n  \"completed\": [\n    {{\n      \"task_id\": \"{task_id}\",\n      \"destination\": \"downloads/2001_10_ok.bin\",\n      \"total_bytes\": 4096,\n      \"resumed_bytes\": 0,\n      \"peer_kind\": \"channel\",\n      \"peer_id\": 2001,\n      \"message_id\": 10\n    }}\n  ],\n  \"skipped_existing\": 1,\n  \"skipped_filtered\": 0,\n  \"skipped_deleted\": 0,\n  \"deleted_ids\": [],\n  \"failed\": [\n    {{\n      \"source\": \"2001/20\",\n      \"error\": \"not found: LOCATION_INVALID\",\n      \"code\": \"not_found\",\n      \"retryable\": false\n    }}\n  ],\n  \"incomplete\": false\n}}\n"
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
        assert_eq!(parsed["failed"][0]["error"], "not found: LOCATION_INVALID");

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
            completed: vec![DownloadedItem {
                task_id: TransferId::new(),
                destination: PathBuf::from("downloads/2001_10_ok.bin"),
                total_bytes: 1024,
                resumed_bytes: 0,
                peer_kind: "channel",
                peer_id: 2001,
                message_id: 10,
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
