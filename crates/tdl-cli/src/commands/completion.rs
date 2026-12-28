use clap::CommandFactory;
use clap_complete::Shell;

use crate::cli::{Cli, CompletionArgs, CompletionShell};
use crate::exit_code::CliError;
use crate::output::write_stdout_bytes;

fn completion_command() -> clap::Command {
    let cmd = Cli::command();
    #[cfg(feature = "mcp")]
    let cmd = {
        // clap_complete suggests hidden options too. Keep globals on the root,
        // and propagate them only to the subcommands that accept them.
        let globals: Vec<_> = cmd
            .get_arguments()
            .filter(|a| a.is_global_set())
            .cloned()
            .collect();
        cmd.mut_args(|arg| arg.global(false))
            .mut_subcommands(|sub| {
                if sub.get_name() == "mcp" {
                    sub
                } else {
                    sub.args(globals.iter().cloned())
                }
            })
    };
    cmd
}

pub fn generate_completion_bytes(shell: CompletionShell) -> Vec<u8> {
    let mut cmd = completion_command();
    let clap_shell = match shell {
        CompletionShell::Bash => Shell::Bash,
        CompletionShell::Zsh => Shell::Zsh,
        CompletionShell::Fish => Shell::Fish,
        CompletionShell::Powershell => Shell::PowerShell,
        CompletionShell::Elvish => Shell::Elvish,
    };
    let mut buf = Vec::new();
    clap_complete::generate(clap_shell, &mut cmd, "tdln", &mut buf);
    buf
}

pub(super) fn run(args: CompletionArgs) -> Result<(), CliError> {
    let bytes = generate_completion_bytes(args.shell);
    write_stdout_bytes(&bytes)
}
