use std::io::{self, Write};
#[cfg(feature = "serve")]
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicI32;
#[cfg(feature = "serve")]
use std::time::Duration;

use serde::Serialize;
use tdl_core::{AppConfig, format_binary_bytes};
#[cfg(feature = "serve")]
use tdl_engine::{CancelToken, EngineHandle};
use tdl_engine::{DownloadOptions, DownloadSummary, EngineError, PlanReceipt, TransferPlan};
#[cfg(feature = "serve")]
use tdl_serve::{ServeConfig, ServeTimeouts, start_serve_session};

use crate::cancel::OnCancel;
#[cfg(feature = "serve")]
use crate::cancel::{cancel_error, interrupted_signal};
use crate::cli::DownloadArgs;
#[cfg(feature = "serve")]
use crate::commands::run_session;
use crate::commands::{run_bootstrapped, run_with_inline_progress};
use crate::config::BootstrapPreset;
#[cfg(feature = "serve")]
use crate::config::SIGNAL_SHUTDOWN_TIMEOUT;
use crate::exit_code::{CliError, CliExit};
use crate::output::{
    OutputConfig, write_diag_line, write_json, write_json_to, write_line, write_stdout_line,
};
use crate::style::{Ink, Outcome, Paint, count, nonzero};

#[derive(Debug, Serialize)]
struct DlItemJson {
    task_id: String,
    destination: String,
    total_bytes: u64,
    resumed_bytes: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    sync_pending: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    file_only_sync: bool,
}

#[derive(Debug, Serialize)]
struct DlFailedJson {
    source: String,
    error: String,
}

#[derive(Debug, Serialize)]
struct DlSummaryJson {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    partial: bool,
    completed: Vec<DlItemJson>,
    skipped_existing: usize,
    skipped_filtered: usize,
    skipped_deleted: usize,
    deleted_ids: Vec<String>,
    failed: Vec<DlFailedJson>,
    #[serde(flatten)]
    receipt: Option<PlanReceipt>,
}

#[cfg(feature = "serve")]
#[derive(Debug, Serialize)]
struct ServeReadyJson {
    url: String,
    token: String,
    allowlist_count: usize,
}

fn download_sources(args: &DownloadArgs) -> Result<Vec<String>, CliError> {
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
    if sources.is_empty() {
        return Err(CliError::Usage("no urls or files provided".to_string()));
    }
    Ok(sources)
}

pub(super) async fn run(
    args: DownloadArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let sources = download_sources(&args)?;

    #[cfg(feature = "serve")]
    if args.serve {
        return run_serve(args, sources, app, output, sig_num).await;
    }

    let opts = DownloadOptions {
        expected_plan: TransferPlan::load(args.expect_plan, "download").await?,
        namespace: app.namespace.clone(),
        dir: args.dir,
        template: app.dl_template.clone(),
        sources,
        include_exts: args.ext_filter.include,
        exclude_exts: args.ext_filter.exclude,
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

    if args.dry_run {
        return preview(opts, app, output, sig_num, args.progress_jsonl).await;
    }

    run_with_inline_progress(
        app,
        output,
        sig_num,
        args.progress_jsonl,
        opts.expected_plan.is_some(),
        |engine, _boot_app, cancel| async move {
            match Box::pin(engine.submit_download(opts, cancel)).await {
                Err(EngineError::PartialDownload { summary, source }) => {
                    Ok((*summary, Some(*source)))
                }
                other => other.map(|summary| (summary, None)),
            }
        },
        move |summary, partial| {
            // Flush published paths before a diagnostic can block or fail on stderr.
            let warnings = download_warnings(&summary, args.progress_jsonl);
            let exit = render_dl_summary_to(
                summary,
                partial,
                output,
                &mut io::stdout().lock(),
                &mut io::stderr(),
            )?;
            for warning in warnings {
                super::write_warning(&output, args.progress_jsonl, &warning)?;
            }
            Ok(exit)
        },
    )
    .await
}

fn download_warnings(summary: &DownloadSummary, progress_jsonl: bool) -> Vec<String> {
    let mut warnings = Vec::new();
    if progress_jsonl {
        warnings.extend(summary.takeout_warning.map(str::to_owned));
    }
    for item in &summary.completed {
        if item.file_only_sync {
            warnings.push(format!(
                "download {} verified and synced, but directory sync failed. The name may be lost on power failure",
                item.task_id
            ));
        } else if progress_jsonl && summary.receipt.is_none() && item.sync_error.is_some() {
            warnings.push(format!(
                "published download {} but sync did not finish",
                item.task_id
            ));
        }
    }
    warnings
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
        let mut verify = 0;
        for item in &items {
            if let Some(id) = item.verify_task_id {
                verify += 1;
                write_stdout_line(&tdl_core::text::sanitize_single_line(&format!(
                    "dry-run: verify {id} -> {}",
                    item.destination.display()
                )))?;
                continue;
            }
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
        let verification = if verify == 0 {
            String::new()
        } else {
            format!("{verify} to verify, ")
        };
        write_stdout_line(&format!(
            "dry-run: {} to download, {verification}{} existing, {} filtered out, {} deleted, {} failed",
            items.len() - verify,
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

impl DlSummaryJson {
    fn new(summary: DownloadSummary, partial: bool) -> Self {
        Self {
            partial,
            receipt: summary.receipt,
            completed: summary
                .completed
                .iter()
                .map(|c| DlItemJson {
                    task_id: c.task_id.to_string(),
                    destination: c.destination.display().to_string(),
                    total_bytes: c.total_bytes,
                    resumed_bytes: c.resumed_bytes,
                    sync_pending: c.sync_error.is_some(),
                    file_only_sync: c.file_only_sync,
                })
                .collect(),
            skipped_existing: summary.skipped_existing,
            skipped_filtered: summary.skipped_filtered,
            skipped_deleted: summary.skipped_deleted,
            deleted_ids: summary.deleted_ids,
            failed: summary
                .failed
                .into_iter()
                .map(|(source, error)| DlFailedJson { source, error })
                .collect(),
        }
    }
}

fn render_dl_summary_to<W1: Write, W2: Write>(
    summary: DownloadSummary,
    partial: bool,
    output: OutputConfig,
    stdout: &mut W1,
    stderr: &mut W2,
) -> Result<CliExit, CliError> {
    let partial = partial || !summary.failed.is_empty();
    let pending = summary
        .completed
        .iter()
        .filter(|c| c.sync_error.is_some())
        .count();
    if output.json || output.jsonl {
        let mark_partial = partial && (summary.receipt.is_some() || pending > 0);
        let json_summary = DlSummaryJson::new(summary, mark_partial);
        if output.jsonl {
            for item in &json_summary.completed {
                write_json_to(stdout, &output, item)?;
            }
        }
        write_json_to(stdout, &output, &json_summary)?;
    } else {
        let paint = Paint::stdout(&output);
        let failed = summary.failed.len();
        let outcome = if !partial && pending == 0 && !summary.completed.is_empty() {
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
                    nonzero(pending, |n| format!("{n} pending sync")),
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
                let clean_error = tdl_core::text::sanitize_single_line(error);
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

    Ok(if partial {
        CliExit::General
    } else {
        CliExit::Ok
    })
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
    use tdl_engine::KernelDownloadResult;

    use super::*;

    fn sample_download(total_bytes: u64) -> KernelDownloadResult {
        KernelDownloadResult {
            task_id: TransferId::new(),
            destination: PathBuf::from("downloads/2001_10_ok.bin"),
            total_bytes,
            resumed_bytes: 0,
            mtime: None,
            sync_error: None,
            file_only_sync: false,
        }
    }

    fn sample_partial_summary() -> DownloadSummary {
        DownloadSummary {
            completed: vec![sample_download(4096)],
            skipped_existing: 1,
            failed: vec![(
                "2001/20".to_string(),
                "item not found: LOCATION_INVALID".to_string(),
            )],
            ..Default::default()
        }
    }

    #[test]
    fn file_only_retry_reports_completion_without_claiming_directory_sync() {
        let mut summary = sample_partial_summary();
        summary.completed[0].file_only_sync = true;
        let warnings = download_warnings(&summary, true);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("directory sync failed"));
        assert!(!warnings[0].contains("ok.bin"));
        let data = serde_json::to_value(DlSummaryJson::new(summary, false)).expect("serialize");
        let item = &data["completed"][0];
        assert_eq!(item["file_only_sync"], true);
        assert!(item.get("sync_pending").is_none());
    }

    /// `--json` prints the pretty summary with a newline. `--jsonl` prints one
    /// compact line per completed file, then the compact summary.
    #[test]
    fn json_and_jsonl_summaries_keep_their_exact_bytes() {
        let summary = sample_partial_summary();
        let task_id = summary.completed[0].task_id;
        let render = |json: bool, jsonl: bool| {
            let mut stdout = Vec::new();
            render_dl_summary_to(
                summary.clone(),
                false,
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
            false,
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
            false,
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
            false,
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

    #[tokio::test]
    async fn canceled_download_reports_a_receipt_write_failure() {
        let cancel = tdl_engine::CancelToken::new();
        cancel.cancel();
        let result = crate::cancel::report_transfer(
            Err(CliError::Signal(2)),
            (sample_partial_summary(), Some(EngineError::Canceled)),
            &cancel,
            &AtomicI32::new(2),
            |summary, partial| {
                render_dl_summary_to(
                    summary,
                    partial,
                    OutputConfig::detect_with(true, false, true, false, false, |_| None),
                    &mut &mut [][..],
                    &mut Vec::new(),
                )
            },
        )
        .await;
        assert!(matches!(result, Err(CliError::Io(_))));
    }

    #[test]
    fn clean_download_summary_returns_exit_ok_with_empty_stderr() {
        let summary = DownloadSummary {
            completed: vec![sample_download(1024)],
            ..Default::default()
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let exit = render_dl_summary_to(
            summary,
            false,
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
