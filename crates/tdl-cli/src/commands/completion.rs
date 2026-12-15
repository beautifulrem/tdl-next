use clap::CommandFactory;
use clap_complete::Shell;

use crate::cli::{Cli, CompletionArgs, CompletionShell};
use crate::exit_code::CliError;
use crate::output::write_stdout_bytes;

pub fn generate_completion_bytes(shell: CompletionShell) -> Vec<u8> {
    let mut cmd = Cli::command();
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
