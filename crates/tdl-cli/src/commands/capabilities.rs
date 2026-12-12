use clap::{ArgAction, Command, CommandFactory};
use serde_json::{Value, json};

use crate::cli::Cli;
use crate::exit_code::{CliError, CliExit};
use crate::output::{OutputConfig, write_json};

pub(super) fn run(output: OutputConfig) -> Result<(), CliError> {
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
            "cli": describe(&cli, true),
        }),
    )
}

fn describe(cmd: &Command, root: bool) -> Value {
    // List inherited globals only once; never render environment values or command debug output.
    let args: Vec<_> = cmd
        .get_arguments()
        .filter(|a| !a.is_hide_set() && (root || !a.is_global_set()))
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
            })
        })
        .collect();
    let children: Vec<_> = cmd
        .get_subcommands()
        .filter(|c| !c.is_hide_set() && c.get_name() != "help")
        .map(|c| describe(c, false))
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
        "args": args,
        "subcommands": children,
    })
}
