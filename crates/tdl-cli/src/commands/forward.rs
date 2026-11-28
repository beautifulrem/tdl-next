use std::sync::atomic::AtomicI32;

use serde::Serialize;
use tdl_core::{AppConfig, ExprEnvKind};
use tdl_engine::{EngineHandle, ForwardMode, ForwardOptions};

use crate::cli::{ForwardArgs, ForwardModeArg};
use crate::commands::{run_cancellable, shutdown_after_run, spawn_signal_cancel_listener};
use crate::config::{BootstrapMode, bootstrap_engine};
use crate::exit_code::{CliError, CliExit};
use crate::output::{
    OutputConfig, write_stdout_json_pretty, write_stdout_jsonl_item, write_stdout_line,
    write_stdout_str,
};
use crate::progress::{InlineProgressTask, InlineRenderOptions};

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
    _sig_num: &AtomicI32,
) -> Result<CliExit, CliError> {
    if args.to.as_deref().is_some_and(|v| v.trim() == "-")
        || args.edit.as_deref().is_some_and(|v| v.trim() == "-")
    {
        write_stdout_str(&EngineHandle::introspect_fields(ExprEnvKind::ForwardEnv))?;
        return Ok(CliExit::Ok);
    }

    if args.from.is_empty() {
        return Err(CliError::Usage("no --from sources provided".to_string()));
    }

    let boot = bootstrap_engine(app.clone(), BootstrapMode::RequireAuth, false).await?;
    let cancel = boot.engine.cancel_token();
    let local_sig = spawn_signal_cancel_listener(cancel.clone());

    let progress = InlineProgressTask::spawn(
        boot.engine.clone(),
        output,
        InlineRenderOptions {
            color: output.color_stderr(),
            debug: boot.app.debug,
            disable_progress_ps: boot.app.disable_progress_ps,
        },
    );

    let mode = match args.mode {
        ForwardModeArg::Direct => ForwardMode::Direct,
        ForwardModeArg::Clone => ForwardMode::Clone,
    };

    let opts = ForwardOptions {
        namespace: boot.app.namespace.clone(),
        from: args.from,
        to_expr: args.to,
        edit_expr: args.edit,
        mode,
        silent: args.silent,
        dry_run: args.dry_run,
        single: args.single,
        desc: args.desc,
        drop_author: args.drop_author,
        drop_captions: args.drop_captions,
    };

    let res = run_cancellable(
        &cancel,
        &local_sig,
        boot.engine.submit_forward(opts, cancel.clone()),
    )
    .await;
    progress.finish().await;
    let summary = shutdown_after_run(boot, &local_sig, res).await?;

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
                "dry-run: from={} msgs=[{}] -> {} (peer={}{}, mode={}, silent={})",
                item.from_peer_id,
                ids,
                item.to_peer_label,
                item.to_peer_id,
                thread_part,
                item.mode,
                item.silent
            ))?;
        }
        write_stdout_line(&format!(
            "Forward complete (forwarded={}, cloned={}, dry_run={}, skipped_deleted={})",
            json_summary.forwarded_count,
            json_summary.cloned_count,
            json_summary.dry_run_count,
            json_summary.skipped_deleted
        ))?;
    }

    Ok(CliExit::Ok)
}
