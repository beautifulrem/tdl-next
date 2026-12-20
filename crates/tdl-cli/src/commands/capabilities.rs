use clap::{ArgAction, Command, CommandFactory};
use serde_json::{Value, json};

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
    let mut cli = Cli::command();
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
        "version" | "completion" | "doctor" | "capabilities" | "ls" | "list" => &["read_only"],
        "download" => &["download", "write_file"],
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
        _ => {}
    }
    flags
}

fn requires(command: &str, arg: &str) -> &'static [&'static str] {
    match (command, arg) {
        ("upload", "topic") => &cli::UPLOAD_TOPIC_REQUIRES,
        ("upload", "inventory") => &cli::UPLOAD_INVENTORY_REQUIRES,
        #[cfg(feature = "serve")]
        ("download", "port") => &cli::PORT_REQUIRES,
        _ => &[],
    }
}

fn describe(cmd: &Command, parent: Option<&Command>) -> Value {
    // List inherited globals only once — on the node where they are declared — and never
    // render environment values or command debug output. A scoped subtree's root keeps
    // inherited globals so it stays self-contained.
    let args: Vec<_> = cmd
        .get_arguments()
        .filter(|a| {
            let inherited = a.is_global_set()
                && parent.is_some_and(|p| {
                    p.get_arguments().any(|i| i.is_global_set() && i.get_id() == a.get_id())
                });
            !a.is_hide_set() && !inherited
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
    let mut description = json!({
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
        "args": args,
        "subcommands": children,
    });
    if cmd
        .get_arguments()
        .any(|a| a.get_long() == Some("expect-plan"))
    {
        description["plan_version"] = tdl_engine::PLAN_VERSION.into();
        description["receipt_version"] = tdl_engine::PLAN_VERSION.into();
        // Include the schema once on direct queries, never three times in the full tree.
        if parent.is_none() {
            description["transfer_schema"] =
                serde_json::from_str(include_str!("../../../../docs/transfer.schema.json"))
                    .expect("embedded transfer schema");
        }
    }
    description
}
