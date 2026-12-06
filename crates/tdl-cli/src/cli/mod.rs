use std::ffi::OsString;

use clap::{Args, Parser, Subcommand, ValueHint};

mod admin_args;
mod args;
mod transfer_args;

pub use admin_args::*;
pub use args::*;
pub use transfer_args::*;

/// TDL Next — Telegram transfer toolkit (`beautifulrem/tdl-next`).
#[derive(Debug, Parser)]
#[command(
    name = "tdln",
    bin_name = "tdln",
    version,
    about = "Telegram transfer toolkit (TDL Next)",
    long_about = "TDL Next — pure-Rust Telegram downloader, uploader, forwarder, chat exporter, HTTP range server, and fullscreen TUI.",
    propagate_version = false,
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,

    #[command(subcommand)]
    pub command: Commands,
}

/// Parses unsigned integer flags with a clear error message for negatives/garbage.
fn parse_count<T>(s: &str) -> Result<T, String>
where
    T: std::str::FromStr,
{
    s.parse::<T>()
        .map_err(|_| format!("expected a non-negative integer, got '{s}'"))
}

#[derive(Debug, Clone, Default, Args)]
#[command(next_help_heading = "Global Options")]
pub struct GlobalArgs {
    /// Account/storage namespace
    #[arg(
        short = 'n',
        long = "ns",
        global = true,
        env = "TDLN_NS",
        value_name = "NS"
    )]
    pub ns: Option<String>,

    /// Storage backend: sqlite (the database stays in the data directory)
    #[arg(
        long = "storage",
        global = true,
        env = "TDLN_STORAGE",
        value_name = "SPEC"
    )]
    pub storage: Option<String>,

    /// Proxy URL (socks5://, socks5h://, http://, https://)
    #[arg(
        long = "proxy",
        global = true,
        env = "TDLN_PROXY",
        hide_env_values = true,
        value_name = "URL",
        value_hint = ValueHint::Url
    )]
    pub proxy: Option<String>,

    /// NTP server (host or host:port) for clock offset sync
    #[arg(
        long = "ntp",
        global = true,
        env = "TDLN_NTP",
        value_name = "HOST",
        value_hint = ValueHint::Hostname
    )]
    pub ntp: Option<String>,

    /// Reconnect timeout duration, e.g. 5m, 30s, 0
    #[arg(
        long = "reconnect-timeout",
        global = true,
        env = "TDLN_RECONNECT_TIMEOUT",
        value_name = "DURATION",
        allow_negative_numbers = true
    )]
    pub reconnect_timeout: Option<String>,

    /// Max transfer workers per item (1..=64)
    #[arg(
        short = 't',
        long = "threads",
        global = true,
        env = "TDLN_THREADS",
        value_name = "N",
        allow_negative_numbers = true,
        value_parser = parse_count::<usize>
    )]
    pub threads: Option<usize>,

    /// Max concurrent transfer tasks (1..=64)
    #[arg(
        short = 'l',
        long = "limit",
        global = true,
        env = "TDLN_LIMIT",
        value_name = "N",
        allow_negative_numbers = true,
        value_parser = parse_count::<usize>
    )]
    pub limit: Option<usize>,

    /// DC media connection pool size (1..=64)
    #[arg(
        long = "pool",
        global = true,
        env = "TDLN_POOL",
        value_name = "N",
        allow_negative_numbers = true,
        value_parser = parse_count::<usize>
    )]
    pub pool: Option<usize>,

    /// Delay between tasks, e.g. 500ms, 1s
    #[arg(
        long = "delay",
        global = true,
        env = "TDLN_DELAY",
        value_name = "DURATION",
        allow_negative_numbers = true
    )]
    pub delay: Option<String>,

    /// Download/upload chunk size in bytes
    #[arg(
        short = 's',
        long = "size",
        global = true,
        env = "TDLN_SIZE",
        value_name = "BYTES",
        allow_negative_numbers = true
    )]
    pub size: Option<i32>,

    /// Output filename template
    #[arg(
        long = "template",
        global = true,
        env = "TDLN_TEMPLATE",
        value_name = "TEMPLATE"
    )]
    pub template: Option<String>,

    /// Enable diagnostic debug logging and verbose progress details
    #[arg(
        long = "debug",
        global = true,
        env = "TDLN_DEBUG",
        value_parser = parse_bool_word
    )]
    pub debug: bool,

    /// Alias for --debug diagnostic output
    #[arg(long = "verbose", global = true)]
    pub verbose: bool,

    /// Disable CPU/Memory/RSS process stats line in inline progress
    #[arg(
        long = "disable-progress-ps",
        global = true,
        env = "TDLN_DISABLE_PROGRESS_PS",
        value_parser = parse_bool_word
    )]
    pub disable_progress_ps: bool,

    /// Emit machine-readable JSON to stdout
    #[arg(long = "json", global = true, conflicts_with = "jsonl")]
    pub json: bool,

    /// Emit machine-readable JSON Lines (one JSON object per line) to stdout
    #[arg(long = "jsonl", global = true, conflicts_with = "json")]
    pub jsonl: bool,

    /// Disable ANSI color output (also honors NO_COLOR and TERM=dumb)
    #[arg(long = "no-color", global = true)]
    pub no_color: bool,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Authenticate a Telegram account (desktop tdata, SMS code, or QR)
    Login(LoginArgs),

    /// Manage authenticated account namespaces
    Account(AccountArgs),

    /// Log out of the active namespace and purge its local session
    Logout(LogoutArgs),

    /// Download media from Telegram message URLs or exported JSON files (alias: dl)
    #[command(alias = "dl")]
    Download(DownloadArgs),

    /// Upload local files or directories to Telegram (alias: up)
    #[command(alias = "up")]
    Upload(UploadArgs),

    /// Forward or clone messages between Telegram chats (alias: fwd)
    #[command(alias = "fwd")]
    Forward(ForwardArgs),

    /// Inspect chats, export message history, or export chat users
    Chat(ChatArgs),

    /// Create a zstd backup archive of all stored namespaces
    Backup(BackupArgs),

    /// Restore namespaces from a .backup.tdln or .backup.tdln.enc archive
    Recover(RecoverArgs),

    /// Check for and apply verified updates from beautifulrem/tdl-next (alias: upgrade)
    #[command(alias = "upgrade")]
    Update(UpdateArgs),

    /// Legacy extensions (deprecated; unsigned execution and /tmp leaks are blocked)
    #[command(
        aliases = ["extensions", "ext"],
        long_about = "Legacy Go tdl extensions are deprecated and unsigned binary execution is blocked in TDL Next for security.\nSee `docs/migration.md` for native `tdln` CLI/JSON/TUI alternatives."
    )]
    Extension(ExtensionArgs),

    /// Run secret-free diagnostics for config, storage, secrets, proxy, NTP, and DCs
    Doctor(DoctorArgs),

    /// Generate shell completion scripts
    Completion(CompletionArgs),

    /// Launch the fullscreen terminal UI
    #[cfg(feature = "tui")]
    Tui(TuiArgs),

    /// Print version and build metadata
    Version(VersionArgs),

    /// Fallback for unknown subcommands (including blocked legacy extensions)
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

/// Parses a boolean flag value or its `TDLN_*` variable with the spellings `docs/cli.md`
/// lists (`1`/`true`/`yes`/`on`, `0`/`false`/`no`/`off`), the same words
/// [`tdl_core::parse_env_bool`] accepts for variables without a flag.
fn parse_bool_word(raw: &str) -> Result<bool, String> {
    tdl_core::parse_env_bool(raw, "the value")
        .map_err(|_| "expected one of 1, true, yes, on, 0, false, no, off".to_string())
}
