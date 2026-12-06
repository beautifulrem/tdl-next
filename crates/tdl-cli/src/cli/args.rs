//! Shared clap argument structs and value enums flattened into subcommands.

use std::fmt;

use clap::{Args, ValueEnum};

use crate::output::OutputConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum TableOutputFormat {
    #[default]
    Table,
    Json,
    Jsonl,
}

#[derive(Debug, Args)]
pub struct TableOutputArgs {
    /// Output format (table, json, jsonl)
    #[arg(short = 'o', long = "output", value_enum, default_value_t = TableOutputFormat::Table)]
    pub output: TableOutputFormat,
}

impl TableOutputArgs {
    /// Resolves effective format, letting global `--json`/`--jsonl` override `-o/--output`.
    pub(crate) const fn resolve(&self, global: OutputConfig) -> TableOutputFormat {
        if global.json {
            TableOutputFormat::Json
        } else if global.jsonl {
            TableOutputFormat::Jsonl
        } else {
            self.output
        }
    }
}

#[derive(Debug, Args)]
pub struct ExtFilterArgs {
    /// Include only these file extensions
    #[arg(
        short = 'i',
        long = "include",
        conflicts_with = "exclude",
        value_name = "EXT",
        value_delimiter = ','
    )]
    pub include: Vec<String>,

    /// Exclude these file extensions
    #[arg(
        short = 'e',
        long = "exclude",
        conflicts_with = "include",
        value_name = "EXT",
        value_delimiter = ','
    )]
    pub exclude: Vec<String>,
}

#[derive(Args)]
pub struct BackupPassphraseArgs {
    /// Passphrase for encrypted backup archives (.backup.tdln.enc)
    #[arg(
        long = "passphrase",
        env = "TDLN_BACKUP_PASSPHRASE",
        hide_env_values = true,
        value_name = "PASSPHRASE"
    )]
    pub passphrase: Option<String>,
}

impl fmt::Debug for BackupPassphraseArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackupPassphraseArgs")
            .field(
                "passphrase",
                &self.passphrase.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}
