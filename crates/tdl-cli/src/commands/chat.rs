use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use serde::Serialize;
use tdl_core::AppConfig;
use tdl_engine::{
    ChatExportOptions, ChatExportType, ChatUsersOptions, format_chats_json, format_chats_jsonl,
    format_chats_table,
};

use crate::cli::{ChatArgs, ChatCommands, ChatExportArgs, ChatExportTypeArg, TableOutputFormat};
use crate::commands::{run_bootstrapped, write_rendered_output};
use crate::config::BootstrapPreset;
use crate::exit_code::{CliError, CliExit};
use crate::output::{OutputConfig, write_json, write_stdout_line};
use crate::style::{Ink, Outcome, Paint, count};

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
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    match args.command {
        ChatCommands::Ls(ls_args) => {
            let chats = run_bootstrapped(
                app,
                BootstrapPreset::Transfer,
                sig_num,
                |engine, _, cancel| async move { engine.list_chats(&cancel).await },
            )
            .await?;

            let fmt = if output.json {
                TableOutputFormat::Json
            } else if output.jsonl {
                TableOutputFormat::Jsonl
            } else {
                ls_args.output
            };

            let rendered = match fmt {
                TableOutputFormat::Table => {
                    // Dim the header row on a color terminal; pipes keep the plain table.
                    let table = format_chats_table(&chats);
                    let paint = Paint::stdout(&output);
                    match table.split_once('\n') {
                        Some((head, rest)) if paint.color => {
                            format!("{}\n{rest}", paint.ink(head, Ink::Dim))
                        }
                        _ => table,
                    }
                }
                TableOutputFormat::Json => format_chats_json(&chats)?,
                TableOutputFormat::Jsonl => format_chats_jsonl(&chats)?,
            };
            write_rendered_output(&rendered)?;
            Ok(CliExit::Ok)
        }
        ChatCommands::Export(exp_args) => {
            let export_type = parse_export_type(&exp_args)?;
            let thread = exp_args.topic.or(exp_args.reply);

            let opts = ChatExportOptions {
                chat: exp_args.chat,
                export_type,
                thread,
                output: exp_args.output,
                with_content: exp_args.with_content,
                raw: exp_args.raw,
                all: exp_args.all,
                takeout: exp_args.takeout,
            };
            let summary = run_bootstrapped(
                app,
                BootstrapPreset::Transfer,
                sig_num,
                |engine, _, cancel| async move { engine.export_chat(opts, cancel).await },
            )
            .await?;

            let export_summary = ChatExportJsonSummary {
                chat_id: summary.chat_id,
                output_path: summary.output_path.display().to_string(),
                exported_count: summary.exported_count,
            };
            if output.json || output.jsonl {
                write_json(&output, &export_summary)?;
            } else {
                write_stdout_line(&Paint::stdout(&output).receipt(
                    Outcome::Ok,
                    &format!(
                        "Exported {} from chat {}",
                        count(summary.exported_count, "message"),
                        summary.chat_id
                    ),
                    &[summary.output_path.display().to_string()],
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

            let opts = ChatUsersOptions {
                chat,
                output: u_args.output,
                raw: u_args.raw,
            };
            let summary = run_bootstrapped(
                app,
                BootstrapPreset::Transfer,
                sig_num,
                |engine, _, cancel| async move { engine.export_users(opts, cancel).await },
            )
            .await?;

            let users_summary = ChatUsersJsonSummary {
                chat_id: summary.chat_id,
                output_path: summary.output_path.display().to_string(),
                users_count: summary.users_count,
                admins_count: summary.admins_count,
                kicked_count: summary.kicked_count,
                banned_count: summary.banned_count,
                bots_count: summary.bots_count,
                skipped_buckets: summary.skipped_buckets.clone(),
            };
            if output.json || output.jsonl {
                write_json(&output, &users_summary)?;
            } else {
                let mut line = format!(
                    "Exported users for chat {} to '{}' (users={}, admins={}, bots={})",
                    summary.chat_id,
                    summary.output_path.display(),
                    summary.users_count,
                    summary.admins_count,
                    summary.bots_count
                );
                if !summary.skipped_buckets.is_empty() {
                    line.push_str(&format!(
                        "; skipped buckets: {} (not visible or permission denied)",
                        summary.skipped_buckets.join(", ")
                    ));
                }
                write_stdout_line(&line)?;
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
            [n] => Err(CliError::Usage(format!(
                "-T last expects a positive -i/--input count, got {n}"
            ))),
            other => Err(CliError::Usage(format!(
                "-T last expects exactly 1 -i/--input value, got {}",
                other.len()
            ))),
        },
    }
}
