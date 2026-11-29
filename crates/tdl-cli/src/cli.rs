use std::ffi::OsString;
use std::path::PathBuf;

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum, ValueHint};

/// TDL Next — Telegram transfer toolkit (`beautifulrem/tdl-next`).
#[derive(Debug, Parser)]
#[command(
    name = "tdln",
    bin_name = "tdln",
    about = "Telegram transfer toolkit (TDL Next)",
    long_about = "TDL Next — pure-Rust Telegram downloader, uploader, forwarder, chat exporter, HTTP range server, and fullscreen TUI.",
    disable_version_flag = true,
    propagate_version = false,
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Clone, Default, Args)]
pub struct GlobalArgs {
    /// Account/storage namespace (env: TDLN_NS)
    #[arg(
        short = 'n',
        long = "ns",
        global = true,
        env = "TDLN_NS",
        value_name = "NS"
    )]
    pub ns: Option<String>,

    /// Storage backend spec, e.g. sqlite or type=sqlite,path=... (env: TDLN_STORAGE)
    #[arg(
        long = "storage",
        global = true,
        env = "TDLN_STORAGE",
        value_name = "SPEC"
    )]
    pub storage: Option<String>,

    /// Proxy URL (socks5://, http://, https://) (env: TDLN_PROXY)
    #[arg(
        long = "proxy",
        global = true,
        env = "TDLN_PROXY",
        value_name = "URL",
        value_hint = ValueHint::Url
    )]
    pub proxy: Option<String>,

    /// NTP server host[:port] for clock offset sync (env: TDLN_NTP)
    #[arg(
        long = "ntp",
        global = true,
        env = "TDLN_NTP",
        value_name = "HOST",
        value_hint = ValueHint::Hostname
    )]
    pub ntp: Option<String>,

    /// Reconnect timeout duration, e.g. 5m, 30s, 0 (env: TDLN_RECONNECT_TIMEOUT)
    #[arg(
        long = "reconnect-timeout",
        global = true,
        env = "TDLN_RECONNECT_TIMEOUT",
        value_name = "DURATION"
    )]
    pub reconnect_timeout: Option<String>,

    /// Max transfer workers per item (1..=64) (env: TDLN_THREADS)
    #[arg(
        short = 't',
        long = "threads",
        global = true,
        env = "TDLN_THREADS",
        value_name = "N"
    )]
    pub threads: Option<usize>,

    /// Max concurrent transfer tasks (1..=64) (env: TDLN_LIMIT)
    #[arg(
        short = 'l',
        long = "limit",
        global = true,
        env = "TDLN_LIMIT",
        value_name = "N"
    )]
    pub limit: Option<usize>,

    /// DC media connection pool size (1..=64) (env: TDLN_POOL)
    #[arg(long = "pool", global = true, env = "TDLN_POOL", value_name = "N")]
    pub pool: Option<usize>,

    /// Delay between tasks, e.g. 500ms, 1s (env: TDLN_DELAY)
    #[arg(
        long = "delay",
        global = true,
        env = "TDLN_DELAY",
        value_name = "DURATION"
    )]
    pub delay: Option<String>,

    /// Download/upload chunk size in bytes (env: TDLN_SIZE)
    #[arg(
        short = 's',
        long = "size",
        global = true,
        env = "TDLN_SIZE",
        value_name = "BYTES"
    )]
    pub size: Option<i32>,

    /// Output filename template (env: TDLN_TEMPLATE)
    #[arg(
        long = "template",
        global = true,
        env = "TDLN_TEMPLATE",
        value_name = "TEMPLATE"
    )]
    pub template: Option<String>,

    /// Enable diagnostic debug logging and verbose progress details (env: TDLN_DEBUG)
    #[arg(
        long = "debug",
        global = true,
        env = "TDLN_DEBUG",
        action = ArgAction::SetTrue,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub debug: bool,

    /// Alias for --debug diagnostic output
    #[arg(long = "verbose", global = true, action = ArgAction::SetTrue)]
    pub verbose: bool,

    /// Disable CPU/Memory/RSS process stats line in inline progress (env: TDLN_DISABLE_PROGRESS_PS)
    #[arg(
        long = "disable-progress-ps",
        global = true,
        env = "TDLN_DISABLE_PROGRESS_PS",
        action = ArgAction::SetTrue,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub disable_progress_ps: bool,

    /// Emit machine-readable JSON to stdout
    #[arg(
        long = "json",
        global = true,
        conflicts_with = "jsonl",
        action = ArgAction::SetTrue
    )]
    pub json: bool,

    /// Emit machine-readable JSON Lines (one JSON object per line) to stdout
    #[arg(
        long = "jsonl",
        global = true,
        conflicts_with = "json",
        action = ArgAction::SetTrue
    )]
    pub jsonl: bool,

    /// Disable ANSI color output (also honors NO_COLOR and TERM=dumb)
    #[arg(long = "no-color", global = true, action = ArgAction::SetTrue)]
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
    Version,

    /// Fallback for unknown subcommands (including blocked legacy extensions)
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LoginTypeArg {
    #[value(alias = "DESKTOP")]
    Desktop,
    #[value(alias = "CODE")]
    Code,
    #[value(alias = "QR")]
    Qr,
}

#[derive(Debug, Args)]
pub struct LoginArgs {
    /// Login method: desktop, code, or qr (default: desktop)
    #[arg(short = 'T', long = "type", value_name = "TYPE", ignore_case = true)]
    pub login_type: Option<LoginTypeArg>,

    /// Deprecated alias for `-T code`
    #[arg(long = "code", hide = true, action = ArgAction::SetTrue)]
    pub code_alias: bool,

    /// Telegram Desktop root directory, tdata directory, or executable path
    #[arg(
        short = 'd',
        long = "desktop",
        value_name = "PATH",
        value_hint = ValueHint::AnyPath
    )]
    pub desktop: Option<PathBuf>,

    /// Telegram Desktop local passcode
    #[arg(short = 'p', long = "passcode", value_name = "PASSCODE")]
    pub passcode: Option<String>,

    /// Non-interactive tdata account index (0-based)
    #[arg(long = "account-index", value_name = "INDEX")]
    pub account_index: Option<u32>,

    /// Non-interactive tdata user ID
    #[arg(long = "user-id", value_name = "USER_ID")]
    pub user_id: Option<i64>,

    /// Log out of Telegram Desktop after importing tdata without prompting
    #[arg(long = "logout-desktop", action = ArgAction::SetTrue)]
    pub logout_desktop: bool,
}

#[derive(Debug, Args)]
pub struct AccountArgs {
    #[command(subcommand)]
    pub command: AccountCommands,
}

#[derive(Debug, Subcommand)]
pub enum AccountCommands {
    /// List authenticated namespaces
    #[command(alias = "list")]
    Ls(AccountLsArgs),

    /// Log out of a namespace and purge its local credentials
    Logout(LogoutArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum TableOutputFormat {
    #[default]
    Table,
    Json,
    Jsonl,
}

#[derive(Debug, Args)]
pub struct AccountLsArgs {
    /// Output format (table, json, jsonl)
    #[arg(short = 'o', long = "output", value_enum, default_value_t = TableOutputFormat::Table)]
    pub output: TableOutputFormat,
}

#[derive(Debug, Args)]
pub struct LogoutArgs {
    /// Optional target namespace override (defaults to global -n/--ns)
    #[arg(value_name = "NAMESPACE")]
    pub namespace: Option<String>,
}

#[derive(Debug, Args)]
pub struct DownloadArgs {
    /// Telegram message URL(s)
    #[arg(
        short = 'u',
        long = "url",
        value_name = "URL",
        value_delimiter = ',',
        value_hint = ValueHint::Url
    )]
    pub urls: Vec<String>,

    /// Exported chat JSON file(s)
    #[arg(
        short = 'f',
        long = "file",
        value_name = "FILE",
        value_delimiter = ',',
        value_hint = ValueHint::FilePath
    )]
    pub files: Vec<PathBuf>,

    /// Output directory for downloaded files
    #[arg(
        short = 'd',
        long = "dir",
        default_value = "downloads",
        value_name = "DIR",
        value_hint = ValueHint::DirPath
    )]
    pub dir: PathBuf,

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

    /// Filter by MIME type prefix (e.g. image/, video/mp4)
    #[arg(long = "mime", value_name = "MIME", value_delimiter = ',')]
    pub mime: Vec<String>,

    /// Minimum media size in bytes
    #[arg(long = "min-size", value_name = "BYTES")]
    pub min_size: Option<u64>,

    /// Maximum media size in bytes
    #[arg(long = "max-size", value_name = "BYTES")]
    pub max_size: Option<u64>,

    /// Rewrite file extension based on detected content MIME type
    #[arg(long = "rewrite-ext", action = ArgAction::SetTrue)]
    pub rewrite_ext: bool,

    /// Skip files whose size/name already matches an existing file
    #[arg(long = "skip-same", action = ArgAction::SetTrue)]
    pub skip_same: bool,

    /// Download in descending message ID order
    #[arg(long = "desc", action = ArgAction::SetTrue)]
    pub desc: bool,

    /// Use Telegram Takeout session
    #[arg(long = "takeout", action = ArgAction::SetTrue)]
    pub takeout: bool,

    /// Automatically expand grouped media albums
    #[arg(long = "group", action = ArgAction::SetTrue)]
    pub group: bool,

    /// Resume incomplete downloads
    #[arg(
        long = "continue",
        conflicts_with = "restart",
        action = ArgAction::SetTrue
    )]
    pub continue_resume: bool,

    /// Restart downloads from scratch
    #[arg(
        long = "restart",
        conflicts_with = "continue_resume",
        action = ArgAction::SetTrue
    )]
    pub restart: bool,

    /// Overwrite existing destination files
    #[arg(long = "overwrite", action = ArgAction::SetTrue)]
    pub overwrite: bool,

    /// Serve resolved media over authenticated localhost HTTP byte-range server
    #[cfg(feature = "serve")]
    #[arg(long = "serve", action = ArgAction::SetTrue)]
    pub serve: bool,

    /// Port for `--serve` HTTP server (bound to 127.0.0.1)
    #[cfg(feature = "serve")]
    #[arg(long = "port", default_value_t = 8080, value_name = "PORT")]
    pub port: u16,
}

#[derive(Debug, Args)]
pub struct UploadArgs {
    /// Local file or directory path(s) to upload
    #[arg(
        short = 'p',
        long = "path",
        required = true,
        value_name = "PATH",
        value_delimiter = ',',
        value_hint = ValueHint::AnyPath
    )]
    pub paths: Vec<PathBuf>,

    /// Target chat username, ID, or URL (defaults to Saved Messages)
    #[arg(
        short = 'c',
        long = "chat",
        allow_negative_numbers = true,
        value_name = "CHAT"
    )]
    pub chat: Option<String>,

    /// Forum topic / reply thread ID (requires --chat)
    #[arg(
        long = "topic",
        requires = "chat",
        value_name = "ID",
        value_parser = clap::value_parser!(i32).range(0..)
    )]
    pub topic: Option<i32>,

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

    /// Upload images as compressed photos instead of documents
    #[arg(long = "photo", action = ArgAction::SetTrue)]
    pub photo: bool,

    /// Upload files in grouped albums (<= 10 per album)
    #[arg(long = "group", action = ArgAction::SetTrue)]
    pub group: bool,

    /// Remove local source files only after server send confirmation
    #[arg(long = "rm", action = ArgAction::SetTrue)]
    pub rm: bool,

    /// Restart upload from scratch instead of reusing upload state
    #[arg(long = "restart", action = ArgAction::SetTrue)]
    pub restart: bool,

    /// Caption text (supports Telegram HTML formatting)
    #[arg(long = "caption", value_name = "TEXT")]
    pub caption: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum ForwardModeArg {
    #[default]
    #[value(alias = "DIRECT")]
    Direct,
    #[value(alias = "CLONE")]
    Clone,
}

#[derive(Debug, Args)]
pub struct ForwardArgs {
    /// Source message URL(s) or exported JSON file(s)
    #[arg(long = "from", value_name = "SOURCE", value_delimiter = ',')]
    pub from: Vec<String>,

    /// Destination peer username, ID, or URL (defaults to Saved Messages)
    #[arg(long = "to", allow_negative_numbers = true, value_name = "PEER")]
    pub to: Option<String>,

    /// Forum topic / reply thread ID in destination chat
    #[arg(
        long = "topic",
        value_name = "ID",
        value_parser = clap::value_parser!(i32).range(0..)
    )]
    pub topic: Option<i32>,

    /// Override message/media caption text (supports Telegram HTML; forces clone mode)
    #[arg(long = "edit", value_name = "TEXT")]
    pub edit: Option<String>,

    /// Forwarding mode: direct or clone
    #[arg(long = "mode", value_enum, ignore_case = true, default_value_t = ForwardModeArg::Direct)]
    pub mode: ForwardModeArg,

    /// Send messages silently without notification sound
    #[arg(long = "silent", action = ArgAction::SetTrue)]
    pub silent: bool,

    /// Preview planned forwarding operations without sending messages
    #[arg(long = "dry-run", action = ArgAction::SetTrue)]
    pub dry_run: bool,

    /// Split media albums and forward items individually
    #[arg(long = "single", action = ArgAction::SetTrue)]
    pub single: bool,

    /// Forward messages in descending ID order
    #[arg(long = "desc", action = ArgAction::SetTrue)]
    pub desc: bool,

    /// Drop original author attribution when forwarding
    #[arg(long = "drop-author", action = ArgAction::SetTrue)]
    pub drop_author: bool,

    /// Drop original media captions when forwarding
    #[arg(long = "drop-captions", action = ArgAction::SetTrue)]
    pub drop_captions: bool,
}

#[derive(Debug, Args)]
pub struct ChatArgs {
    #[command(subcommand)]
    pub command: ChatCommands,
}

#[derive(Debug, Subcommand)]
pub enum ChatCommands {
    /// List accessible chats and forum topics
    Ls(ChatLsArgs),

    /// Export chat message history to an atomic JSON file
    Export(ChatExportArgs),

    /// Export chat/channel participant buckets to a JSON file
    Users(ChatUsersArgs),
}

#[derive(Debug, Args)]
pub struct ChatLsArgs {
    /// Output format (table, json, jsonl)
    #[arg(short = 'o', long = "output", value_enum, default_value_t = TableOutputFormat::Table)]
    pub output: TableOutputFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum ChatExportTypeArg {
    #[default]
    #[value(alias = "TIME")]
    Time,
    #[value(alias = "ID")]
    Id,
    #[value(alias = "LAST")]
    Last,
}

#[derive(Debug, Clone, Args)]
pub struct ChatExportArgs {
    /// Target chat username, numeric ID, or URL (defaults to Saved Messages)
    #[arg(
        short = 'c',
        long = "chat",
        allow_negative_numbers = true,
        value_name = "CHAT"
    )]
    pub chat: Option<String>,

    /// Export range mode: time, id, or last
    #[arg(short = 'T', long = "type", value_enum, ignore_case = true, default_value_t = ChatExportTypeArg::Time)]
    pub export_type: ChatExportTypeArg,

    /// Export replies in a specific forum topic / thread ID
    #[arg(
        long = "topic",
        value_name = "ID",
        value_parser = clap::value_parser!(i32).range(0..)
    )]
    pub topic: Option<i32>,

    /// Alias for --topic
    #[arg(
        long = "reply",
        value_name = "ID",
        value_parser = clap::value_parser!(i32).range(0..)
    )]
    pub reply: Option<i32>,

    /// Range bounds (`start,end` for time/id; `count` for last)
    #[arg(short = 'i', long = "input", value_name = "INT", value_delimiter = ',')]
    pub input: Vec<i64>,

    /// Output JSON file path
    #[arg(
        short = 'o',
        long = "output",
        default_value = "tdln-export.json",
        value_name = "FILE",
        value_hint = ValueHint::FilePath
    )]
    pub output: PathBuf,

    /// Include message text content in exported records
    #[arg(long = "with-content", action = ArgAction::SetTrue)]
    pub with_content: bool,

    /// Include raw message metadata in exported records
    #[arg(long = "raw", action = ArgAction::SetTrue)]
    pub raw: bool,

    /// Include text-only and non-media messages
    #[arg(long = "all", action = ArgAction::SetTrue)]
    pub all: bool,

    /// Use Telegram Takeout session
    #[arg(long = "takeout", action = ArgAction::SetTrue)]
    pub takeout: bool,
}

#[derive(Debug, Args)]
pub struct ChatUsersArgs {
    /// Target chat username, numeric ID, or URL
    #[arg(
        short = 'c',
        long = "chat",
        allow_negative_numbers = true,
        value_name = "CHAT"
    )]
    pub chat: Option<String>,

    /// Output JSON file path
    #[arg(
        short = 'o',
        long = "output",
        default_value = "tdln-users.json",
        value_name = "FILE",
        value_hint = ValueHint::FilePath
    )]
    pub output: PathBuf,

    /// Include raw user fields
    #[arg(long = "raw", action = ArgAction::SetTrue)]
    pub raw: bool,
}

#[derive(Debug, Args)]
pub struct BackupArgs {
    /// Destination backup file path (defaults to YYYY-MM-DD-HH_MM_SS.backup.tdln)
    #[arg(
        short = 'd',
        long = "dst",
        value_name = "FILE",
        value_hint = ValueHint::FilePath
    )]
    pub dst: Option<PathBuf>,

    /// Encrypt backup archive using a passphrase (.backup.tdln.enc)
    #[arg(long = "passphrase", value_name = "PASSPHRASE")]
    pub passphrase: Option<String>,

    /// Prompt for an encryption passphrase interactively
    #[arg(long = "encrypt", action = ArgAction::SetTrue)]
    pub encrypt: bool,
}

#[derive(Debug, Args)]
pub struct RecoverArgs {
    /// Backup archive file (.backup.tdln or .backup.tdln.enc)
    #[arg(
        short = 'f',
        long = "file",
        required = true,
        value_name = "FILE",
        value_hint = ValueHint::FilePath
    )]
    pub file: PathBuf,

    /// Decryption passphrase for encrypted backups
    #[arg(long = "passphrase", value_name = "PASSPHRASE")]
    pub passphrase: Option<String>,
}

#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// Skip interactive confirmation and apply update immediately
    #[arg(short = 'y', long = "yes", action = ArgAction::SetTrue)]
    pub yes: bool,

    /// Check for available releases without downloading or replacing binary
    #[arg(long = "dry-run", action = ArgAction::SetTrue)]
    pub dry_run: bool,

    /// Target release tag (e.g. v1.2.3)
    #[arg(short = 'v', long = "version", value_name = "TAG")]
    pub version: Option<String>,

    /// Force reinstall even if current version matches latest
    #[arg(short = 'f', long = "force", action = ArgAction::SetTrue)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct ExtensionArgs {
    /// Preview extension action without modifying the filesystem
    #[arg(long = "dry-run", global = true, action = ArgAction::SetTrue)]
    pub dry_run: bool,

    #[command(subcommand)]
    pub command: ExtensionCommands,
}

#[derive(Debug, Subcommand)]
pub enum ExtensionCommands {
    /// List legacy extensions without executing them
    #[command(alias = "ls")]
    List,

    /// Blocked in TDL Next (unsigned binary extensions are deprecated)
    Install(ExtensionInstallArgs),

    /// Blocked in TDL Next (unsigned binary extensions are deprecated)
    Upgrade(ExtensionUpgradeArgs),

    /// Remove a legacy extension directory safely (or preview with --dry-run)
    Remove(ExtensionRemoveArgs),
}

#[derive(Debug, Args)]
pub struct ExtensionInstallArgs {
    /// Force flag (still blocked for unsigned extensions)
    #[arg(long = "force", action = ArgAction::SetTrue)]
    pub force: bool,

    /// Extension repository or path(s)
    #[arg(required = true, value_name = "TARGET")]
    pub targets: Vec<String>,
}

#[derive(Debug, Args)]
pub struct ExtensionUpgradeArgs {
    /// Optional extension name(s)
    #[arg(value_name = "NAME")]
    pub names: Vec<String>,
}

#[derive(Debug, Args)]
pub struct ExtensionRemoveArgs {
    /// Extension name(s)
    #[arg(required = true, value_name = "NAME")]
    pub names: Vec<String>,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Optional SNTP server host[:port] to probe live
    #[arg(
        long = "ntp-probe",
        value_name = "HOST",
        value_hint = ValueHint::Hostname
    )]
    pub ntp_probe: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    Powershell,
    Elvish,
}

#[derive(Debug, Args)]
pub struct CompletionArgs {
    /// Target shell (bash, zsh, fish, powershell, elvish)
    #[arg(value_enum, value_name = "SHELL")]
    pub shell: CompletionShell,
}

#[cfg(feature = "tui")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TuiViewArg {
    Transfers,
    Queue,
    History,
    Chats,
    Network,
    Accounts,
}

#[cfg(feature = "tui")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TuiColorArg {
    Auto,
    Mono,
    Ansi16,
    Ansi256,
    Truecolor,
}

#[cfg(feature = "tui")]
#[derive(Debug, Args)]
pub struct TuiArgs {
    /// Initial TUI view
    #[arg(long = "view", value_enum, value_name = "VIEW")]
    pub view: Option<TuiViewArg>,

    /// Disable mouse capture
    #[arg(long = "no-mouse", action = ArgAction::SetTrue)]
    pub no_mouse: bool,

    /// Terminal color palette mode
    #[arg(long = "color", value_enum, default_value_t = TuiColorArg::Auto, value_name = "MODE")]
    pub color: TuiColorArg,
}
