use std::ffi::OsString;
use std::fmt;

use clap::{Args, CommandFactory, Parser, Subcommand, ValueHint};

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

impl Cli {
    /// Builds the `clap::Command` with propagated globals hidden on `mcp`, since `tdln mcp`
    /// reads `TDLN_*` environment variables and rejects global CLI flags at runtime.
    pub fn build_command() -> clap::Command {
        let cmd = Self::command();
        #[cfg(feature = "mcp")]
        let cmd = {
            let hidden_globals: Vec<_> = cmd
                .get_arguments()
                .filter(|arg| arg.is_global_set())
                .cloned()
                .map(|arg| arg.hide(true))
                .collect();
            cmd.mut_subcommand("mcp", |sub| {
                hidden_globals.into_iter().fold(sub, clap::Command::arg)
            })
        };
        cmd
    }
}

/// Parses a video quality such as `720p` or `720`.
fn parse_video_quality(s: &str) -> Result<u32, String> {
    s.strip_suffix(['p', 'P'])
        .unwrap_or(s)
        .parse::<std::num::NonZeroU32>()
        .map(std::num::NonZeroU32::get)
        .map_err(|_| format!("expected a quality such as 720p, got '{s}'"))
}

/// Parses unsigned integer flags with a clear error message for negatives/garbage.
fn parse_count<T>(s: &str) -> Result<T, String>
where
    T: std::str::FromStr,
{
    s.parse::<T>()
        .map_err(|_| format!("expected a non-negative integer, got '{s}'"))
}

#[derive(Clone, Default, Args)]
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

    /// Measure clock offset via SNTP (host or host:port) without changing the clock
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

    /// Delay between download starts in a batch, e.g. 500ms, 1s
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

    /// Write a final JSON error record to stderr on failure, preserving stdout and exit status.
    #[arg(long, global = true)]
    pub json_errors: bool,

    /// Disable ANSI color output (also honors NO_COLOR and TERM=dumb)
    #[arg(long = "no-color", global = true)]
    pub no_color: bool,
}

impl fmt::Debug for GlobalArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GlobalArgs")
            .field("ns", &self.ns)
            .field("storage", &self.storage)
            .field("proxy", &self.proxy.as_ref().map(|_| "[REDACTED]"))
            .field("ntp", &self.ntp)
            .field("reconnect_timeout", &self.reconnect_timeout)
            .field("threads", &self.threads)
            .field("limit", &self.limit)
            .field("pool", &self.pool)
            .field("delay", &self.delay)
            .field("size", &self.size)
            .field("template", &self.template)
            .field("debug", &self.debug)
            .field("verbose", &self.verbose)
            .field("disable_progress_ps", &self.disable_progress_ps)
            .field("json", &self.json)
            .field("jsonl", &self.jsonl)
            .field("json_errors", &self.json_errors)
            .field("no_color", &self.no_color)
            .finish()
    }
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

    /// Describe compiled commands and flags as versioned JSON, without connecting.
    #[command(alias = "schema")]
    Capabilities {
        /// Limit discovery to a command path, e.g. `chat export`
        #[arg(value_name = "COMMAND")]
        path: Vec<String>,
    },

    /// Print the guide for AI agents that matches this version
    Skill,

    /// Serve the Model Context Protocol on stdin and stdout, for AI agents without a shell
    #[cfg(feature = "mcp")]
    #[command(
        after_help = "Global options are not accepted by `tdln mcp`; configure settings via `TDLN_*` environment variables instead."
    )]
    Mcp {
        /// Also offer the tools that send to Telegram: upload and forward
        #[arg(long)]
        allow_send: bool,
    },

    /// Launch the fullscreen terminal UI
    #[cfg(feature = "tui")]
    Tui(TuiArgs),

    /// Print version and build metadata
    Version(VersionArgs),

    /// Fallback for unknown subcommands (including blocked legacy extensions)
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

impl Commands {
    /// True when the command asked for JSON Lines progress on stderr (`--progress-jsonl`).
    pub(crate) fn progress_jsonl(&self) -> bool {
        match self {
            Self::Download(args) => args.progress_jsonl,
            Self::Upload(args) => args.progress_jsonl,
            Self::Forward(args) => args.progress_jsonl,
            _ => false,
        }
    }
}

/// Parses a boolean flag value or its `TDLN_*` variable with the spellings `docs/cli.md`
/// lists (`1`/`true`/`yes`/`on`, `0`/`false`/`no`/`off`), the same words
/// [`tdl_core::parse_env_bool`] accepts for variables without a flag.
fn parse_bool_word(raw: &str) -> Result<bool, String> {
    tdl_core::parse_env_bool(raw, "the value")
        .map_err(|_| "expected one of 1, true, yes, on, 0, false, no, off".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_args_debug_redacts_secrets() {
        let cli = Cli::try_parse_from([
            "tdln",
            "--proxy",
            "socks5://alice:s3cret@127.0.0.1:1080",
            "login",
            "--passcode",
            "top-secret-passcode",
        ])
        .expect("parse login");
        let dbg = format!("{cli:?}");
        for secret in ["alice", "s3cret", "top-secret-passcode"] {
            assert!(!dbg.contains(secret), "{secret} leaked in {dbg}");
        }
        assert!(dbg.contains("[REDACTED]"));

        let backup = Cli::try_parse_from(["tdln", "backup", "--passphrase", "vault-passphrase"])
            .expect("parse backup");
        let bdbg = format!("{backup:?}");
        assert!(!bdbg.contains("vault-passphrase"), "{bdbg}");
        assert!(bdbg.contains("[REDACTED]"));
    }
}
