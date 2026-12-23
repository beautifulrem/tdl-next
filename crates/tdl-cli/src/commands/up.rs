use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use serde::Serialize;
use tdl_core::AppConfig;
use tdl_engine::{PlanReceipt, TransferPlan, UploadOptions, UploadSummary};

use crate::cancel::OnCancel;
use crate::cli::UploadArgs;
use crate::commands::{run_bootstrapped, run_transfer};
use crate::config::BootstrapPreset;
use crate::exit_code::{CliError, CliExit};
use crate::output::{OutputConfig, write_json, write_stdout_line};
use crate::style::{Outcome, Paint, count, nonzero};

#[derive(Debug, Serialize)]
struct UpItemJson {
    source_path: String,
    thumb_path: Option<String>,
    target_peer_id: i64,
    target_peer_kind: &'static str,
    sent_message_ids: Vec<i32>,
}

#[derive(Debug, Serialize)]
struct UpSummaryJson {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    partial: bool,
    uploaded: Vec<UpItemJson>,
    skipped_idempotent: usize,
    removed_files: Vec<String>,
    #[serde(flatten)]
    receipt: Option<PlanReceipt>,
}

pub(super) async fn run(
    args: UploadArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    if args.paths.is_empty() {
        return Err(CliError::Usage(
            "missing upload paths (-p/--path)".to_string(),
        ));
    }

    let opts = UploadOptions {
        namespace: app.namespace.clone(),
        paths: args.paths,
        include_exts: args.ext_filter.include,
        exclude_exts: args.ext_filter.exclude,
        chat: args.chat,
        topic_id: args.topic,
        caption: args.caption,
        photo: args.photo,
        group: args.group,
        remove: args.rm,
        restart: args.restart,
        plan: args.plan,
        expected_plan: TransferPlan::load(args.expect_plan, "upload").await?,
    };

    if args.dry_run {
        return preview(opts, app, output, sig_num).await;
    }

    run_transfer(
        app,
        output,
        sig_num,
        args.progress_jsonl,
        opts.expected_plan.is_some(),
        |engine, cancel| async move {
            let mut summary = Box::pin(engine.submit_upload(opts, cancel)).await?;
            let error = summary.error.take();
            Ok((summary, error))
        },
        |summary, partial| render_summary(summary, partial, output),
    )
    .await
}

fn render_summary(
    summary: UploadSummary,
    partial: bool,
    output: OutputConfig,
) -> Result<CliExit, CliError> {
    if output.json || output.jsonl {
        let json_summary = UpSummaryJson {
            partial,
            uploaded: summary
                .uploaded
                .into_iter()
                .map(|u| UpItemJson {
                    source_path: u.source_path.display().to_string(),
                    thumb_path: u.thumb_path.as_ref().map(|p| p.display().to_string()),
                    target_peer_id: u.target.id,
                    target_peer_kind: u.target.kind.as_str(),
                    sent_message_ids: u.sent_message_ids,
                })
                .collect(),
            skipped_idempotent: summary.skipped_idempotent,
            removed_files: summary
                .removed_files
                .iter()
                .map(|p| p.display().to_string())
                .collect(),
            receipt: summary.receipt,
        };
        if output.jsonl {
            for item in &json_summary.uploaded {
                write_json(&output, item)?;
            }
        }
        write_json(&output, &json_summary)?;
    } else {
        write_stdout_line(&Paint::stdout(&output).receipt(
            if partial {
                Outcome::Partial
            } else {
                Outcome::Ok
            },
            &format!("Uploaded {}", count(summary.uploaded.len(), "file")),
            &[
                nonzero(summary.skipped_idempotent, |n| {
                    format!("{n} already uploaded")
                }),
                nonzero(summary.removed_files.len(), |n| {
                    format!("{} removed locally", count(n, "file"))
                }),
            ],
        ))?;
    }

    Ok(CliExit::Ok)
}

async fn preview(
    opts: UploadOptions,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let remove = opts.remove;
    let restart = opts.restart;
    let (items, summary) = run_bootstrapped(
        OnCancel::Drop,
        app,
        BootstrapPreset::Preview,
        sig_num,
        |engine, _, cancel| async move { Box::pin(engine.preview_upload(opts, cancel)).await },
    )
    .await?;
    if let Some(plan) = &summary.plan {
        write_json(&output, plan)?;
    } else if output.json || output.jsonl {
        write_json(&output, &summary.listing(&items, remove, restart))?;
    } else {
        for item in &items {
            write_stdout_line(&tdl_core::text::sanitize_single_line(&format!(
                "dry-run: {} -> {} {} (batch {})",
                item.source_path.display(),
                item.target_peer_kind,
                item.target_peer_id,
                item.batch
            )))?;
        }
        for path in &summary.would_remove_files {
            write_stdout_line(&tdl_core::text::sanitize_single_line(&format!(
                "dry-run: would remove {}",
                path.display()
            )))?;
        }
        write_stdout_line(&format!(
            "dry-run: {} to upload, {} already uploaded{}",
            items.len(),
            summary.skipped_idempotent,
            if remove {
                "; source removal requested"
            } else {
                ""
            }
        ))?;
    }
    Ok(CliExit::Ok)
}
