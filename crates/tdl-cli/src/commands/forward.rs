use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use serde::Serialize;
use tdl_core::AppConfig;
use tdl_engine::{ForwardMode, ForwardOptions};

use crate::cli::{ForwardArgs, ForwardModeArg};
use crate::commands::run_with_inline_progress;
use crate::exit_code::{CliError, CliExit};
use crate::output::{
    OutputConfig, write_stdout_json_pretty, write_stdout_jsonl_item, write_stdout_line,
};
use crate::style::{Ink, Outcome, Paint, count, nonzero};

#[derive(Debug, Serialize)]
struct ForwardDryRunItemJson {
    from_peer_id: i64,
    message_ids: Vec<i32>,
    to_peer_id: i64,
    to_peer_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    topic_id: Option<i32>,
    mode: &'static str,
    silent: bool,
}

#[derive(Debug, Serialize)]
struct ForwardSummaryJson {
    forwarded_count: usize,
    cloned_count: usize,
    dry_run_count: usize,
    skipped_deleted: usize,
    deleted_ids: Vec<String>,
    sent_message_ids: Vec<i32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    dry_run_items: Vec<ForwardDryRunItemJson>,
}

pub async fn run(
    args: ForwardArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    if args.from.is_empty() {
        return Err(CliError::Usage("no --from sources provided".to_string()));
    }

    let mode = match args.mode {
        ForwardModeArg::Direct => ForwardMode::Direct,
        ForwardModeArg::Clone => ForwardMode::Clone,
    };

    let summary = run_with_inline_progress(app, output, sig_num, |engine, boot_app, cancel| {
        let opts = ForwardOptions {
            namespace: boot_app.namespace,
            from: args.from,
            to: args.to,
            topic_id: args.topic,
            edit: args.edit,
            mode,
            silent: args.silent,
            dry_run: args.dry_run,
            single: args.single,
            desc: args.desc,
            drop_author: args.drop_author,
            drop_captions: args.drop_captions,
        };
        async move { engine.submit_forward(opts, cancel).await }
    })
    .await?;

    let dry_run_items = summary
        .dry_run_items
        .into_iter()
        .map(|item| ForwardDryRunItemJson {
            from_peer_id: item.from_peer_id,
            message_ids: item.message_ids,
            to_peer_id: item.to_peer_id,
            to_peer_label: item.to_peer_label,
            topic_id: item.topic_id,
            mode: match item.mode {
                ForwardMode::Direct => "direct",
                ForwardMode::Clone => "clone",
            },
            silent: item.silent,
        })
        .collect();

    let json_summary = ForwardSummaryJson {
        forwarded_count: summary.forwarded_count,
        cloned_count: summary.cloned_count,
        dry_run_count: summary.dry_run_count,
        skipped_deleted: summary.skipped_deleted,
        deleted_ids: summary.deleted_ids,
        sent_message_ids: summary.sent_message_ids,
        dry_run_items,
    };

    if output.json {
        write_stdout_json_pretty(&json_summary)?;
    } else if output.jsonl {
        write_stdout_jsonl_item(&json_summary)?;
    } else {
        let paint = Paint::stdout(&output);
        for item in &json_summary.dry_run_items {
            let ids = item
                .message_ids
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let thread_part = item
                .topic_id
                .map(|t| format!(", thread={t}"))
                .unwrap_or_default();
            write_stdout_line(&format!(
                "{} from={} msgs=[{}] -> {} {}",
                paint.ink("dry-run:", Ink::Dim),
                item.from_peer_id,
                ids,
                paint.ink(&item.to_peer_label, Ink::Key),
                paint.ink(
                    &format!(
                        "(peer={}{}, mode={}, silent={})",
                        item.to_peer_id, thread_part, item.mode, item.silent
                    ),
                    Ink::Dim
                )
            ))?;
        }
        let sent = json_summary.forwarded_count + json_summary.cloned_count;
        write_stdout_line(&paint.receipt(
            Outcome::Ok,
            &if sent == 0 && json_summary.dry_run_count > 0 {
                format!(
                    "Dry run: {} would be forwarded",
                    count(json_summary.dry_run_count, "message")
                )
            } else {
                format!("Forwarded {}", count(sent, "message"))
            },
            &[
                nonzero(json_summary.cloned_count, |n| format!("{n} cloned")),
                nonzero(json_summary.dry_run_count * usize::from(sent > 0), |n| {
                    format!("{n} planned in dry run")
                }),
                nonzero(json_summary.skipped_deleted, |n| {
                    format!("{n} deleted in Telegram")
                }),
            ],
        ))?;
    }

    Ok(CliExit::Ok)
}
