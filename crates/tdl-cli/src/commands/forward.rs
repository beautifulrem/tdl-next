use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use serde::Serialize;
use tdl_core::AppConfig;
use tdl_engine::{ForwardMode, ForwardOptions, ForwardSummary, TransferPlan};

use crate::cancel::OnCancel;
use crate::cli::{ForwardArgs, ForwardModeArg};
use crate::commands::{run_bootstrapped, run_transfer};
use crate::config::BootstrapPreset;
use crate::exit_code::{CliError, CliExit};
use crate::output::{OutputConfig, write_json, write_stdout_line};
use crate::style::{Ink, Outcome, Paint, count, nonzero};

pub(super) async fn run(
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

    let opts = ForwardOptions {
        namespace: app.namespace.clone(),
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
        expected_plan: TransferPlan::load(args.expect_plan, "forward").await?,
    };

    if args.dry_run {
        let summary = run_bootstrapped(
            OnCancel::Drain,
            app,
            BootstrapPreset::Preview,
            sig_num,
            |engine, _, cancel| async move { Box::pin(engine.submit_forward(opts, cancel)).await },
        )
        .await?;
        if output.json || output.jsonl {
            write_json(&output, &summary.plan)?;
        } else {
            render_forward_text(&summary, false, &output)?;
        }
        return Ok(CliExit::Ok);
    }
    run_transfer(
        app,
        output,
        sig_num,
        args.progress_jsonl,
        opts.expected_plan.is_some(),
        |engine, cancel| async move {
            let mut summary = Box::pin(engine.submit_forward(opts, cancel)).await?;
            let error = summary.error.take();
            Ok((summary, error))
        },
        |summary, partial| {
            if output.json || output.jsonl {
                write_json(&output, &ForwardJson { partial, summary })?;
            } else {
                render_forward_text(&summary, partial, &output)?;
            }
            Ok(CliExit::Ok)
        },
    )
    .await
}

#[derive(Serialize)]
struct ForwardJson {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    partial: bool,
    #[serde(flatten)]
    summary: ForwardSummary,
}

fn render_forward_text(
    summary: &ForwardSummary,
    partial: bool,
    output: &OutputConfig,
) -> Result<(), CliError> {
    let paint = Paint::stdout(output);
    for item in &summary.dry_run_items {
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
                    "(peer={}{}, kind={}, mode={}, silent={})",
                    item.to_peer_id,
                    thread_part,
                    item.to_peer_kind,
                    item.mode.as_str(),
                    item.silent
                ),
                Ink::Dim
            )
        ))?;
    }
    let sent = summary.forwarded_count + summary.cloned_count;
    write_stdout_line(&paint.receipt(
        if partial {
            Outcome::Partial
        } else {
            Outcome::Ok
        },
        &if sent == 0 && summary.dry_run_count > 0 {
            format!(
                "Dry run: {} would be forwarded",
                count(summary.dry_run_count, "message")
            )
        } else {
            format!("Forwarded {}", count(sent, "message"))
        },
        &[
            nonzero(summary.cloned_count, |n| format!("{n} cloned")),
            nonzero(summary.dry_run_count * usize::from(sent > 0), |n| {
                format!("{n} planned in dry run")
            }),
            nonzero(summary.skipped_deleted, |n| {
                format!("{n} deleted in Telegram")
            }),
        ],
    ))
}
