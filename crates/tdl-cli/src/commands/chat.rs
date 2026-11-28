use std::sync::atomic::AtomicI32;

use serde::Serialize;
use tdl_core::{AppConfig, ExprEnvKind};
use tdl_engine::{
    ChatExportOptions, ChatExportType, ChatUsersOptions, EngineHandle, format_chats_json,
    format_chats_jsonl, format_chats_table,
};

use crate::cli::{ChatArgs, ChatCommands, ChatExportArgs, ChatExportTypeArg, TableOutputFormat};
use crate::commands::{run_cancellable, shutdown_after_run, spawn_signal_cancel_listener};
use crate::config::{BootstrapMode, bootstrap_engine};
use crate::exit_code::{CliError, CliExit};
use crate::output::{
    OutputConfig, write_stdout_json_pretty, write_stdout_jsonl_item, write_stdout_line,
    write_stdout_str,
};

#[derive(Debug, Serialize)]
struct ChatExportJsonSummary {
    chat_id: i64,
    output_path: String,
    exported_count: usize,
}

#[derive(Debug, Serialize)]
struct ChatUsersJsonSummary {
    chat_id: i64,
    output_path: String,
    users_count: usize,
    admins_count: usize,
    kicked_count: usize,
    banned_count: usize,
    bots_count: usize,
    skipped_buckets: Vec<String>,
}

pub async fn run(
    args: ChatArgs,
    app: AppConfig,
    output: OutputConfig,
    _sig_num: &AtomicI32,
) -> Result<CliExit, CliError> {
    match args.command {
        ChatCommands::Ls(ls_args) => {
            if ls_args.filter.as_deref().is_some_and(|f| f.trim() == "-") {
                write_stdout_str(&EngineHandle::introspect_fields(ExprEnvKind::ChatDialog))?;
                return Ok(CliExit::Ok);
            }

            let boot = bootstrap_engine(app, BootstrapMode::RequireAuth, false).await?;
            let cancel = boot.engine.cancel_token();
            let local_sig = spawn_signal_cancel_listener(cancel.clone());
            let res = run_cancellable(
                &cancel,
                &local_sig,
                boot.engine.list_chats(ls_args.filter.as_deref(), &cancel),
            )
            .await;
            let chats = shutdown_after_run(boot, &local_sig, res).await?;

            let fmt = if output.json {
                TableOutputFormat::Json
            } else if output.jsonl {
                TableOutputFormat::Jsonl
            } else {
                ls_args.output
            };

            let rendered = match fmt {
                TableOutputFormat::Table => format_chats_table(&chats),
                TableOutputFormat::Json => format_chats_json(&chats)?,
                TableOutputFormat::Jsonl => format_chats_jsonl(&chats)?,
            };
            if !rendered.is_empty() {
                if rendered.ends_with('\n') {
                    write_stdout_str(&rendered)?;
                } else {
                    write_stdout_line(&rendered)?;
                }
            }
            Ok(CliExit::Ok)
        }
        ChatCommands::Export(exp_args) => {
            if exp_args.filter.as_deref().is_some_and(|f| f.trim() == "-") {
                write_stdout_str(&EngineHandle::introspect_fields(ExprEnvKind::EnvMessage))?;
                return Ok(CliExit::Ok);
            }

            let export_type = parse_export_type(&exp_args)?;
            let thread = exp_args.topic.or(exp_args.reply);

            let boot = bootstrap_engine(app, BootstrapMode::RequireAuth, false).await?;
            let cancel = boot.engine.cancel_token();
            let local_sig = spawn_signal_cancel_listener(cancel.clone());
            let opts = ChatExportOptions {
                chat: exp_args.chat,
                export_type,
                thread,
                filter_expr: exp_args.filter,
                output: exp_args.output,
                with_content: exp_args.with_content,
                raw: exp_args.raw,
                all: exp_args.all,
                takeout: exp_args.takeout,
            };
            let res = run_cancellable(
                &cancel,
                &local_sig,
                boot.engine.export_chat(opts, cancel.clone()),
            )
            .await;
            let summary = shutdown_after_run(boot, &local_sig, res).await?;

            let export_summary = ChatExportJsonSummary {
                chat_id: summary.chat_id,
                output_path: summary.output_path.display().to_string(),
                exported_count: summary.exported_count,
            };
            if output.json {
                write_stdout_json_pretty(&export_summary)?;
            } else if output.jsonl {
                write_stdout_jsonl_item(&export_summary)?;
            } else {
                write_stdout_line(&format!(
                    "Exported {} message(s) from chat {} to '{}'",
                    summary.exported_count,
                    summary.chat_id,
                    summary.output_path.display()
                ))?;
            }
            Ok(CliExit::Ok)
        }
        ChatCommands::Users(u_args) => {
            let chat = u_args
                .chat
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CliError::Usage("missing domain id (-c/--chat is required)".into()))?
                .to_string();

            let boot = bootstrap_engine(app, BootstrapMode::RequireAuth, false).await?;
            let cancel = boot.engine.cancel_token();
            let local_sig = spawn_signal_cancel_listener(cancel.clone());
            let res = run_cancellable(
                &cancel,
                &local_sig,
                boot.engine.export_users(
                    ChatUsersOptions {
                        chat,
                        output: u_args.output,
                        raw: u_args.raw,
                    },
                    cancel.clone(),
                ),
            )
            .await;
            let summary = shutdown_after_run(boot, &local_sig, res).await?;

            let users_summary = ChatUsersJsonSummary {
                chat_id: summary.chat_id,
                output_path: summary.output_path.display().to_string(),
                users_count: summary.users_count,
                admins_count: summary.admins_count,
                kicked_count: summary.kicked_count,
                banned_count: summary.banned_count,
                bots_count: summary.bots_count,
                skipped_buckets: summary.skipped_buckets,
            };
            if output.json {
                write_stdout_json_pretty(&users_summary)?;
            } else if output.jsonl {
                write_stdout_jsonl_item(&users_summary)?;
            } else {
                write_stdout_line(&format!(
                    "Exported users for chat {} to '{}' (users={}, admins={}, bots={})",
                    summary.chat_id,
                    summary.output_path.display(),
                    summary.users_count,
                    summary.admins_count,
                    summary.bots_count
                ))?;
            }
            Ok(CliExit::Ok)
        }
    }
}

pub fn parse_export_type(args: &ChatExportArgs) -> Result<ChatExportType, CliError> {
    match args.export_type {
        ChatExportTypeArg::Time => match args.input.as_slice() {
            [] => Ok(ChatExportType::Time {
                start: None,
                end: None,
            }),
            [a, b] => {
                let start = i32::try_from(*a).map_err(|_| {
                    CliError::Usage(format!("time range start '{a}' overflows i32"))
                })?;
                let end = i32::try_from(*b)
                    .map_err(|_| CliError::Usage(format!("time range end '{b}' overflows i32")))?;
                Ok(ChatExportType::Time {
                    start: Some(start),
                    end: Some(end),
                })
            }
            other => Err(CliError::Usage(format!(
                "-T time expects 0 or 2 -i/--input values, got {}",
                other.len()
            ))),
        },
        ChatExportTypeArg::Id => match args.input.as_slice() {
            [] => Ok(ChatExportType::Id {
                min_id: None,
                max_id: None,
            }),
            [a, b] => {
                let min_id = i32::try_from(*a)
                    .map_err(|_| CliError::Usage(format!("id range start '{a}' overflows i32")))?;
                let max_id = i32::try_from(*b)
                    .map_err(|_| CliError::Usage(format!("id range end '{b}' overflows i32")))?;
                Ok(ChatExportType::Id {
                    min_id: Some(min_id),
                    max_id: Some(max_id),
                })
            }
            other => Err(CliError::Usage(format!(
                "-T id expects 0 or 2 -i/--input values, got {}",
                other.len()
            ))),
        },
        ChatExportTypeArg::Last => match args.input.as_slice() {
            [n] if *n > 0 => {
                let count = usize::try_from(*n)
                    .map_err(|_| CliError::Usage(format!("invalid -i/--input count '{n}'")))?;
                Ok(ChatExportType::Last { count })
            }
            other => Err(CliError::Usage(format!(
                "-T last expects exactly 1 positive -i/--input value, got {}",
                other.len()
            ))),
        },
    }
}
