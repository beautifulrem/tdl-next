use clap::{ArgAction, Command};
use schemars::{JsonSchema, generate::SchemaSettings};
use serde_json::{Value, json};
use tdl_engine::ForwardSummary;

use super::{dl::DlSummaryJson, up::UpSummaryJson};
use crate::cli::{self, Cli};
use crate::exit_code::{CliError, CliExit};
use crate::output::{OutputConfig, write_json};

pub(super) fn run(output: OutputConfig, path: &[String]) -> Result<(), CliError> {
    let exits = [
        CliExit::Ok,
        CliExit::General,
        CliExit::Usage,
        CliExit::Auth,
        CliExit::Network,
        CliExit::Storage,
        CliExit::Integrity,
        CliExit::SigHup,
        CliExit::SigInt,
        CliExit::SigTerm,
    ];
    let mut cli = Cli::build_command();
    cli.build();
    let mut selected = &cli;
    for name in path {
        selected = selected
            .find_subcommand(name)
            .filter(|c| visible(c))
            .ok_or_else(|| CliError::Usage(format!("unknown command path: {}", path.join(" "))))?;
    }
    write_json(
        &output,
        &json!({
            "schema_version": 1,
            "version": env!("CARGO_PKG_VERSION"),
            "features": {
                "tui": cfg!(feature = "tui"),
                "serve": cfg!(feature = "serve"),
                "mcp": cfg!(feature = "mcp"),
            },
            "exit_codes": exits.map(|exit| json!({
                "exit_code": exit.as_u8(),
                "category": exit.category(),
            })),
            "output_modes": {
                "stdout": ["text", "json", "jsonl"],
                "list": ["table", "json", "jsonl"],
                "errors": "--json-errors",
                "progress": "--progress-jsonl",
            },
            "cli": describe(selected, None),
        }),
    )
}

fn visible(cmd: &Command) -> bool {
    !cmd.is_hide_set() && cmd.get_name() != "help"
}

// Describe user-visible operations, not incidental cache or session maintenance.
fn side_effects(cmd: &Command) -> &'static [&'static str] {
    match cmd.get_name() {
        "tdln" | "account" | "chat" | "extension" => &[],
        "version" | "completion" | "doctor" | "capabilities" | "skill" | "ls" | "list" => {
            &["read_only"]
        }
        "download" | "mcp" => &["download", "write_file"],
        // A real upload can finish a previously confirmed --rm journal.
        "upload" => &["upload", "send", "delete"],
        "forward" => &["send", "download", "upload"], // clone fallback
        "export" | "users" | "backup" => &["write_file"],
        "recover" => &["write_state", "delete"],
        // Desktop import can also remove the selected local session after a prompt.
        "login" => &["login", "write_state", "logout", "delete"],
        "logout" => &["logout", "delete"],
        "update" => &["download", "replace_binary"],
        "remove" => &["delete"],
        "install" | "upgrade" => &["blocked"],
        "tui" => &[
            "login",
            "download",
            "write_file",
            "write_state",
            "logout",
            "delete",
            "replace_binary",
        ],
        _ => &["unknown"],
    }
}

fn effects_by_flag(cmd: &Command) -> Value {
    let mut flags = json!({});
    if cmd.get_arguments().any(|a| a.get_long() == Some("dry-run"))
        && !matches!(cmd.get_name(), "extension" | "install" | "upgrade")
    {
        flags["dry-run"] = json!(["read_only"]);
    }
    match cmd.get_name() {
        "upload" => flags["rm"] = json!(side_effects(cmd)),
        "login" => flags["logout-desktop"] = json!(side_effects(cmd)),
        "update" => flags["notify"] = json!(["write_state"]),
        "download" if cfg!(feature = "serve") => flags["serve"] = json!(["serve"]),
        "mcp" => {
            flags["allow-send"] = json!(["download", "write_file", "upload", "send", "delete"]);
        }
        _ => {}
    }
    flags
}

fn requires(command: &str, arg: &str) -> &'static [&'static str] {
    match (command, arg) {
        ("download" | "upload", "topic") | ("download", "incremental") => &cli::CHAT_REQUIRES,
        ("download", "watch") => &cli::WATCH_REQUIRES,
        ("upload", "plan") => &cli::UPLOAD_PLAN_REQUIRES,
        #[cfg(feature = "serve")]
        ("download", "port") => &cli::PORT_REQUIRES,
        _ => &[],
    }
}

/// JSON Schema of the `--json` result, for commands that transfer files or messages.
fn output_schema(cmd: &Command) -> Option<Value> {
    fn of<T: JsonSchema>() -> Option<Value> {
        let settings = SchemaSettings::draft2020_12().for_serialize();
        Some(settings.into_generator().into_root_schema_for::<T>().into())
    }
    match cmd.get_name() {
        "download" => of::<DlSummaryJson>(),
        "upload" => of::<UpSummaryJson>(),
        "forward" => of::<ForwardSummary>(),
        _ => None,
    }
}

fn describe(cmd: &Command, parent: Option<&Command>) -> Value {
    // List inherited globals only once — on the node where they are declared — and never
    // render environment values or command debug output. A scoped subtree's root keeps
    // inherited globals so it stays self-contained.
    let args: Vec<_> = cmd
        .get_arguments()
        .filter(|a| {
            let excluded_global = a.is_global_set()
                && (cmd.get_name() == "mcp"
                    || parent.is_some_and(|p| {
                        p.get_arguments()
                            .any(|i| i.is_global_set() && i.get_id() == a.get_id())
                    }));
            !a.is_hide_set() && !excluded_global
        })
        .map(|a| {
            let choices = a.get_possible_values();
            json!({
                "id": a.get_id().as_str(),
                "long": a.get_long(),
                "short": a.get_short(),
                "aliases": a.get_all_aliases().unwrap_or_default(),
                "help": a.get_help().map(ToString::to_string),
                "required": a.is_required_set(),
                "global": a.is_global_set(),
                "positional": a.is_positional(),
                "takes_value": a.get_action().takes_values(),
                "repeatable": matches!(a.get_action(), ArgAction::Append | ArgAction::Count),
                "value_names": a.get_value_names().unwrap_or_default().iter().map(|v| v.as_str()).collect::<Vec<_>>(),
                "delimiter": a.get_value_delimiter(),
                // Declared `default_value`s only — never env-backed or config-resolved values.
                "defaults": a.get_default_values().iter().map(|v| v.to_string_lossy()).collect::<Vec<_>>(),
                "choices": choices.iter().filter(|v| !v.is_hide_set()).map(|v| v.get_name()).collect::<Vec<_>>(),
                "conflicts": cmd.get_arg_conflicts_with(a).iter().map(|v| v.get_id().as_str()).collect::<Vec<_>>(),
                "requires": requires(cmd.get_name(), a.get_id().as_str()),
            })
        })
        .collect();
    let children: Vec<_> = cmd
        .get_subcommands()
        .filter(|c| visible(c))
        .map(|c| describe(c, Some(cmd)))
        .collect();
    json!({
        "name": cmd.get_name(),
        "aliases": cmd.get_all_aliases().collect::<Vec<_>>(),
        "about": cmd.get_about().map(ToString::to_string),
        "interaction": match cmd.get_name() {
            "tui" => "tty_required",
            "login" | "backup" | "recover" | "update" => "may_prompt",
            _ => "none",
        },
        "side_effects": side_effects(cmd),
        "effects_by_flag": effects_by_flag(cmd),
        "output_schema": output_schema(cmd),
        "args": args,
        "subcommands": children,
    })
}
