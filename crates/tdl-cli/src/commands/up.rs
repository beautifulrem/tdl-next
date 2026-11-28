use std::sync::atomic::AtomicI32;

use serde::Serialize;
use tdl_core::{AppConfig, ExprEnvKind};
use tdl_engine::{EngineHandle, UploadOptions};

use crate::cli::UploadArgs;
use crate::commands::{run_cancellable, shutdown_after_run, spawn_signal_cancel_listener};
use crate::config::{BootstrapMode, bootstrap_engine};
use crate::exit_code::{CliError, CliExit};
use crate::output::{
    OutputConfig, write_stdout_json_pretty, write_stdout_jsonl_item, write_stdout_line,
    write_stdout_str,
};
use crate::progress::{InlineProgressTask, InlineRenderOptions};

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
    _sig_num: &AtomicI32,
) -> Result<CliExit, CliError> {
    if args.to.as_deref().is_some_and(|v| v.trim() == "-")
        || args.caption.as_deref().is_some_and(|v| v.trim() == "-")
    {
        write_stdout_str(&EngineHandle::introspect_fields(ExprEnvKind::UploadEnv))?;
        return Ok(CliExit::Ok);
    }

    if args.paths.is_empty() {
        return Err(CliError::Usage(
            "missing upload paths (-p/--path)".to_string(),
        ));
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

    let opts = UploadOptions {
        namespace: boot.app.namespace.clone(),
        paths: args.paths,
        include_exts: args.include,
        exclude_exts: args.exclude,
        chat: args.chat,
        topic_id: args.topic,
        to_expr: args.to,
        caption_expr: args.caption,
        photo: args.photo,
        group: args.group,
        remove: args.rm,
        restart: args.restart,
    };

    let res = run_cancellable(
        &cancel,
        &local_sig,
        boot.engine.submit_upload(opts, cancel.clone()),
    )
    .await;
    progress.finish().await;
    let summary = shutdown_after_run(boot, &local_sig, res).await?;

    let json_summary = UpSummaryJson {
        uploaded: summary
            .uploaded
            .iter()
            .map(|u| UpItemJson {
                source_path: u.source_path.display().to_string(),
                thumb_path: u.thumb_path.as_ref().map(|p| p.display().to_string()),
                target_peer_id: u.target.id,
                sent_message_ids: u.sent_message_ids.clone(),
            })
            .collect(),
        skipped_idempotent: summary.skipped_idempotent,
        removed_files: summary
            .removed_files
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
    };

    if output.json {
        write_stdout_json_pretty(&json_summary)?;
    } else if output.jsonl {
        for item in &json_summary.uploaded {
            write_stdout_jsonl_item(item)?;
        }
        write_stdout_jsonl_item(&json_summary)?;
    } else {
        write_stdout_line(&format!(
            "Uploaded {} file(s) (skipped_idempotent={}, removed={})",
            json_summary.uploaded.len(),
            json_summary.skipped_idempotent,
            json_summary.removed_files.len()
        ))?;
    }

    Ok(CliExit::Ok)
}
