use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use serde::Serialize;
use tdl_core::AppConfig;
use tdl_engine::UploadOptions;

use crate::cli::UploadArgs;
use crate::commands::run_with_inline_progress;
use crate::exit_code::{CliError, CliExit};
use crate::output::{OutputConfig, write_json, write_stdout_line};
use crate::style::{Outcome, Paint, count, nonzero};

#[derive(Debug, Serialize)]
struct UpItemJson {
    source_path: String,
    thumb_path: Option<String>,
    target_peer_id: i64,
    sent_message_ids: Vec<i32>,
}

#[derive(Debug, Serialize)]
struct UpSummaryJson {
    uploaded: Vec<UpItemJson>,
    skipped_idempotent: usize,
    removed_files: Vec<String>,
}

pub async fn run(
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

    let summary = run_with_inline_progress(app, output, sig_num, |engine, boot_app, cancel| {
        let opts = UploadOptions {
            namespace: boot_app.namespace,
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
        async move { Box::pin(engine.submit_upload(opts, cancel)).await }
    })
    .await?;

    if output.json || output.jsonl {
        let json_summary = UpSummaryJson {
            uploaded: summary
                .uploaded
                .into_iter()
                .map(|u| UpItemJson {
                    source_path: u.source_path.display().to_string(),
                    thumb_path: u.thumb_path.as_ref().map(|p| p.display().to_string()),
                    target_peer_id: u.target.id,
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
                write_json(&output, item)?;
            }
        }
        write_json(&output, &json_summary)?;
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
