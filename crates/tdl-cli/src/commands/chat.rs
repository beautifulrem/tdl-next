use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use tdl_core::AppConfig;
use tdl_engine::{
    ChatDialogRecord, ChatExportOptions, ChatExportType, ChatUsersOptions, format_chats_json,
    format_chats_jsonl, format_chats_table,
};

use crate::cancel::OnCancel;
use crate::cli::{
    ChatArgs, ChatCommands, ChatExportArgs, ChatExportTypeArg, ChatLsArgs, ChatUsersArgs,
    TableOutputFormat,
};
use crate::commands::{run_bootstrapped, write_rendered_output};
use crate::config::BootstrapPreset;
use crate::exit_code::{CliError, CliExit};
use crate::output::{OutputConfig, copy_to_stdout, write_json, write_stdout_line};
use crate::style::{Ink, Outcome, Paint, count};

pub(super) async fn run(
    args: ChatArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    match args.command {
        ChatCommands::Ls(ls_args) => run_ls(ls_args, app, output, sig_num).await,
        ChatCommands::Export(exp_args) => run_export(exp_args, app, output, sig_num).await,
        ChatCommands::Users(u_args) => run_users(u_args, app, output, sig_num).await,
    }
}

async fn run_ls(
    ls_args: ChatLsArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let mut chats = run_bootstrapped(
        OnCancel::Drain,
        app,
        BootstrapPreset::Preview,
        sig_num,
        |engine, _, cancel| async move { engine.list_chats(&cancel).await },
    )
    .await?;
    if let Some(name) = &ls_args.name {
        chats.retain(|chat| name_matches(chat, name));
    }
    if let Some(max) = ls_args.max {
        chats.truncate(max.get());
    }

    for warning in chats.iter().filter_map(|chat| chat.topics_error.as_deref()) {
        super::write_warning(&output, false, warning)?;
    }
    let rendered = match ls_args.format.resolve(output) {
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

/// The file that stands in for `-o -`. It is in the data directory, which only the user can
/// read, and is removed when the command ends.
struct StdoutExport(PathBuf);

impl StdoutExport {
    /// Points `output` at the stand-in file if it is `-`.
    fn take(output: &mut PathBuf, app: &AppConfig) -> Option<Self> {
        (output.as_os_str() == "-").then(|| {
            *output = app
                .data_dir
                .join(format!("stdout-export-{}.json", std::process::id()));
            Self(output.clone())
        })
    }

    /// Opens the finished export and removes its name. A reader that stops reading can
    /// block the copy for good, and a process that is killed then leaves nothing behind.
    fn open(&self) -> Result<std::fs::File, CliError> {
        let file = std::fs::File::open(&self.0).map_err(CliError::Io)?;
        std::fs::remove_file(&self.0).map_err(CliError::Io)?;
        Ok(file)
    }

    /// Prints the finished export as the only content of stdout.
    fn print(&self) -> Result<CliExit, CliError> {
        copy_to_stdout(&mut self.open()?)?;
        Ok(CliExit::Ok)
    }
}

impl Drop for StdoutExport {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// True if the name or the username of `chat` contains `text`, ignoring case.
fn name_matches(chat: &ChatDialogRecord, text: &str) -> bool {
    // Letter by letter: `str::to_lowercase` gives a final Σ another form than one in a word.
    let fold = |text: &str| -> String { text.chars().flat_map(char::to_lowercase).collect() };
    let text = fold(text);
    // A basic group has "-" in place of a username.
    fold(&chat.visible_name).contains(&text)
        || (chat.username != "-" && fold(&chat.username).contains(&text))
}

async fn run_export(
    exp_args: ChatExportArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let export_type = parse_export_type(&exp_args)?;
    let mut export_path = exp_args.output;
    let stdout_export = StdoutExport::take(&mut export_path, &app);
    let opts = ChatExportOptions {
        chat: exp_args.chat,
        export_type,
        thread: exp_args.topic.or(exp_args.reply),
        output: export_path,
        with_content: exp_args.with_content,
        raw: exp_args.raw,
        all: exp_args.all,
        takeout: exp_args.takeout,
    };
    let summary = run_bootstrapped(
        OnCancel::Drain,
        app,
        BootstrapPreset::Transfer,
        sig_num,
        |engine, _, cancel| async move { engine.export_chat(opts, cancel).await },
    )
    .await?;

    if let Some(warning) = summary.takeout_warning {
        super::write_warning(&output, false, warning)?;
    }
    if let Some(export) = stdout_export {
        return export.print();
    }
    if output.json || output.jsonl {
        write_json(&output, &summary)?;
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

async fn run_users(
    u_args: ChatUsersArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let chat = u_args
        .chat
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CliError::Usage("missing domain id (-c/--chat is required)".into()))?
        .to_string();

    let mut export_path = u_args.output;
    let stdout_export = StdoutExport::take(&mut export_path, &app);
    let opts = ChatUsersOptions {
        chat,
        output: export_path,
        raw: u_args.raw,
    };
    let summary = run_bootstrapped(
        OnCancel::Drain,
        app,
        BootstrapPreset::Transfer,
        sig_num,
        |engine, _, cancel| async move { engine.export_users(opts, cancel).await },
    )
    .await?;

    let skipped = (!summary.skipped_buckets.is_empty()).then(|| {
        format!(
            "skipped buckets: {} (not visible or permission denied)",
            summary.skipped_buckets.join(", ")
        )
    });
    if let Some(export) = stdout_export {
        // The export has no field for this, so an empty list would look complete.
        if let Some(skipped) = &skipped {
            super::write_warning(&output, false, skipped)?;
        }
        return export.print();
    }
    if output.json || output.jsonl {
        write_json(&output, &summary)?;
    } else {
        let mut line = format!(
            "Exported users for chat {} to '{}' (users={}, admins={}, bots={})",
            summary.chat_id,
            summary.output_path.display(),
            summary.users_count,
            summary.admins_count,
            summary.bots_count
        );
        if let Some(skipped) = skipped {
            line.push_str(&format!("; {skipped}"));
        }
        write_stdout_line(&line)?;
    }
    Ok(CliExit::Ok)
}

fn parse_i32_bounds(input: &[i64], kind: &str) -> Result<(Option<i32>, Option<i32>), CliError> {
    match input {
        [] => Ok((None, None)),
        [a, b] => {
            let start = i32::try_from(*a)
                .map_err(|_| CliError::Usage(format!("{kind} range start '{a}' overflows i32")))?;
            let end = i32::try_from(*b)
                .map_err(|_| CliError::Usage(format!("{kind} range end '{b}' overflows i32")))?;
            Ok((Some(start), Some(end)))
        }
        other => Err(CliError::Usage(format!(
            "-T {kind} expects 0 or 2 -i/--input values, got {}",
            other.len()
        ))),
    }
}

pub fn parse_export_type(args: &ChatExportArgs) -> Result<ChatExportType, CliError> {
    match args.export_type {
        ChatExportTypeArg::Time => {
            let (start, end) = parse_i32_bounds(&args.input, "time")?;
            Ok(ChatExportType::Time { start, end })
        }
        ChatExportTypeArg::Id => {
            let (min_id, max_id) = parse_i32_bounds(&args.input, "id")?;
            Ok(ChatExportType::Id { min_id, max_id })
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stand_in_file_is_readable_after_its_name_is_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let export = StdoutExport(dir.path().join("stdout-export-1.json"));
        std::fs::write(&export.0, "{}").expect("write");
        let mut file = export.open().expect("open");
        assert!(!export.0.exists());
        let mut text = String::new();
        std::io::Read::read_to_string(&mut file, &mut text).expect("read");
        assert_eq!(text, "{}");
    }

    #[test]
    fn name_matches_names_and_real_usernames() {
        let chat = |visible_name: &str, username: &str| ChatDialogRecord {
            id: 1,
            target: String::new(),
            dialog_type: "group".into(),
            visible_name: visible_name.into(),
            username: username.into(),
            topics: Vec::new(),
            topics_error: None,
        };
        assert!(name_matches(&chat("Family", "-"), "fam"));
        assert!(!name_matches(&chat("Family", "-"), "-"));
        assert!(name_matches(&chat("Family-Friends", "-"), "-"));
        assert!(name_matches(&chat("News", "Daily_News"), "daily_"));
        assert!(name_matches(&chat("ΟΔΟΣ", ""), "Σ"));
        assert!(!name_matches(&chat("News", ""), "family"));
    }
}
