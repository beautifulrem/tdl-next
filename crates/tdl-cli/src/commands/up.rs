use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use schemars::JsonSchema;
use serde::Serialize;
use tdl_core::AppConfig;
use tdl_engine::{TransferPlan, UploadOptions, UploadSummary, UploadedItemResult};

use crate::cancel::OnCancel;
use crate::cli::UploadArgs;
use crate::commands::{run_bootstrapped, run_with_inline_progress};
use crate::config::BootstrapPreset;
use crate::exit_code::{CliError, CliExit};
use crate::output::{OutputConfig, write_json, write_stdout_line};
use crate::style::{Outcome, Paint, count, nonzero};

#[derive(Debug, Serialize, JsonSchema)]
struct UpItemJson {
    source_path: String,
    thumb_path: Option<String>,
    target_peer_id: i64,
    target_peer_kind: &'static str,
    sent_message_ids: Vec<i32>,
}

impl From<UploadedItemResult> for UpItemJson {
    fn from(item: UploadedItemResult) -> Self {
        Self {
            source_path: item.source_path.display().to_string(),
            thumb_path: item.thumb_path.map(|p| p.display().to_string()),
            target_peer_id: item.target.id,
            target_peer_kind: item.target.kind.as_str(),
            sent_message_ids: item.sent_message_ids,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct UpSummaryJson {
    uploaded: Vec<UpItemJson>,
    skipped_idempotent: usize,
    skipped: Vec<UpItemJson>,
    removed_files: Vec<String>,
    incomplete: bool,
}

fn write_summary_json(output: &OutputConfig, summary: UploadSummary) -> Result<(), CliError> {
    let summary = UpSummaryJson {
        uploaded: summary.uploaded.into_iter().map(Into::into).collect(),
        skipped_idempotent: summary.skipped_idempotent,
        skipped: summary.skipped.into_iter().map(Into::into).collect(),
        removed_files: summary
            .removed_files
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
        incomplete: summary.incomplete,
    };
    if output.jsonl {
        for item in &summary.uploaded {
            write_json(output, item)?;
        }
    }
    write_json(output, &summary)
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

    let mut summary = UploadSummary::default();
    let result = &mut summary;
    let outcome = run_with_inline_progress(
        app,
        output,
        sig_num,
        args.progress_jsonl,
        |engine, _boot_app, cancel| async move {
            Box::pin(engine.submit_upload_into(opts, cancel, result)).await
        },
    )
    .await;
    let json = output.json || output.jsonl;
    if let Err(err) = outcome {
        let nothing_done = summary.uploaded.is_empty()
            && summary.skipped.is_empty()
            && summary.removed_files.is_empty();
        if json && !nothing_done {
            // The reason the run stopped matters more than a closed stdout.
            let _ = write_summary_json(&output, summary);
        }
        return Err(err);
    }

    if json {
        write_summary_json(&output, summary)?;
    } else {
        write_stdout_line(&Paint::stdout(&output).receipt(
            Outcome::Ok,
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
