use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use serde::Serialize;
use tdl_core::AppConfig;
use tdl_engine::{
    EngineError, PlanReceipt, TransferPlan, UploadOptions, UploadRecovery, UploadSummary,
};

use crate::cancel::OnCancel;
use crate::cli::UploadArgs;
use crate::commands::{run_bootstrapped, run_with_inline_progress};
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
    recovery: UploadRecovery,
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
        expected_plan: TransferPlan::load(args.expect_plan, "upload").await?,
        fingerprint_preview: args.plan,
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
    };

    if args.dry_run {
        return preview(opts, app, output, sig_num).await;
    }

    run_with_inline_progress(
        app,
        output,
        sig_num,
        args.progress_jsonl,
        opts.expected_plan.is_some(),
        |engine, _boot_app, cancel| async move {
            match Box::pin(engine.submit_upload(opts, cancel)).await {
                Err(EngineError::PartialUpload { summary, source })
                    if summary.receipt.is_some() || output.json || output.jsonl =>
                {
                    Ok((*summary, Some(*source)))
                }
                other => other.map(|summary| (summary, None)),
            }
        },
        move |summary, partial| {
            render_upload(summary, &output, partial)?;
            Ok(CliExit::Ok)
        },
    )
    .await
}

fn render_upload(
    summary: UploadSummary,
    output: &OutputConfig,
    partial: bool,
) -> Result<(), CliError> {
    let recovery = summary.recovery;
    let partial = partial
        || !recovery.unconfirmed_removals.is_empty()
        || !recovery.blocked_restorations.is_empty();
    if output.json || output.jsonl {
        let json_summary = UpSummaryJson {
            partial,
            recovery,
            receipt: summary.receipt,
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
        };
        if output.jsonl {
            for item in &json_summary.uploaded {
                write_json(output, item)?;
            }
        }
        write_json(output, &json_summary)?;
    } else {
        write_stdout_line(&Paint::stdout(output).receipt(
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
                nonzero(recovery.restorations.len(), |n| {
                    format!("{} restored", count(n, "file"))
                }),
                nonzero(recovery.blocked_restorations.len(), |n| {
                    format!("{} blocked", count(n, "restoration"))
                }),
                nonzero(recovery.previously_removed_files.len(), |n| {
                    format!("{} removed earlier", count(n, "file"))
                }),
                nonzero(recovery.previously_restored_files.len(), |n| {
                    format!("{} restored earlier", count(n, "file"))
                }),
                nonzero(recovery.unconfirmed_removals.len(), |n| {
                    format!("{} unconfirmed", count(n, "removal"))
                }),
            ],
        ))?;
    }

    Ok(())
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
    match (output.json || output.jsonl, &summary.plan) {
        (_, Some(plan)) => write_json(&output, plan)?,
        (true, None) => write_json(&output, &summary.inventory(&items, remove, restart))?,
        (false, None) => {
            let uploads = items.iter().map(|item| {
                format!(
                    "dry-run: {} -> {} {} (batch {})",
                    item.source_path.display(),
                    item.target_peer_kind,
                    item.target_peer_id,
                    item.batch
                )
            });
            let planned = summary
                .would_remove_files
                .iter()
                .map(|p| format!("dry-run: would remove {}", p.display()));
            for line in uploads.chain(planned) {
                write_stdout_line(&tdl_core::text::sanitize_single_line(&line))?;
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
    }
    Ok(CliExit::Ok)
}
