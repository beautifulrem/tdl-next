//! Per-subcommand clap argument structs and value enums.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum, ValueHint};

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
    #[arg(long = "code", hide = true)]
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
    #[arg(
        long = "account-index",
        conflicts_with = "user_id",
        value_name = "INDEX",
        value_parser = super::parse_count::<u32>
    )]
    pub account_index: Option<u32>,

    /// Non-interactive tdata user ID
    #[arg(
        long = "user-id",
        conflicts_with = "account_index",
        value_name = "USER_ID"
    )]
    pub user_id: Option<i64>,

    /// Log out of Telegram Desktop after importing tdata without prompting
    #[arg(long = "logout-desktop")]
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
        env = "TDLN_DOWNLOAD_DIR",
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
    #[arg(long = "min-size", value_name = "BYTES", allow_negative_numbers = true, value_parser = super::parse_count::<u64>)]
    pub min_size: Option<u64>,

    /// Maximum media size in bytes
    #[arg(long = "max-size", value_name = "BYTES", allow_negative_numbers = true, value_parser = super::parse_count::<u64>)]
    pub max_size: Option<u64>,

    /// Rewrite file extension based on detected content MIME type
    #[arg(long = "rewrite-ext")]
    pub rewrite_ext: bool,

    /// Skip files whose size/name already matches an existing file
    #[arg(long = "skip-same")]
    pub skip_same: bool,

    /// Download in descending message ID order
    #[arg(long = "desc")]
    pub desc: bool,

    /// Use Telegram Takeout session
    #[arg(long = "takeout")]
    pub takeout: bool,

    /// Automatically expand grouped media albums
    #[arg(long = "group")]
    pub group: bool,

    /// Resume incomplete downloads
    #[arg(long = "continue", conflicts_with = "restart")]
    pub continue_resume: bool,

    /// Restart downloads from scratch
    #[arg(long = "restart", conflicts_with = "continue_resume")]
    pub restart: bool,

    /// Overwrite existing destination files
    #[arg(long = "overwrite")]
    pub overwrite: bool,

    /// Serve resolved media over authenticated localhost HTTP byte-range server
    #[cfg(feature = "serve")]
    #[arg(
        long = "serve",
        conflicts_with_all = [
            "include",
            "exclude",
            "mime",
            "min_size",
            "max_size",
            "rewrite_ext",
            "skip_same",
            "desc",
            "group",
            "continue_resume",
            "restart",
            "overwrite",
        ]
    )]
    pub serve: bool,

    /// Port for `--serve` HTTP server (bound to 127.0.0.1)
    #[cfg(feature = "serve")]
    #[arg(
        long = "port",
        requires = "serve",
        default_value_t = 8080,
        value_name = "PORT",
        allow_negative_numbers = true,
        value_parser = super::parse_count::<u16>
    )]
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
    #[arg(long = "photo")]
    pub photo: bool,

    /// Upload files in grouped albums (<= 10 per album)
    #[arg(long = "group")]
    pub group: bool,

    /// Remove local source files only after server send confirmation
    #[arg(long = "rm")]
    pub rm: bool,

    /// Restart upload from scratch instead of reusing upload state
    #[arg(long = "restart")]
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
    #[arg(long = "silent")]
    pub silent: bool,

    /// Preview planned forwarding operations without sending messages
    #[arg(long = "dry-run")]
    pub dry_run: bool,

    /// Split media albums and forward items individually
    #[arg(long = "single")]
    pub single: bool,

    /// Forward messages in descending ID order
    #[arg(long = "desc")]
    pub desc: bool,

    /// Drop original author attribution when forwarding
    #[arg(long = "drop-author")]
    pub drop_author: bool,

    /// Drop original media captions when forwarding
    #[arg(long = "drop-captions")]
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
        conflicts_with = "reply",
        value_name = "ID",
        value_parser = clap::value_parser!(i32).range(0..)
    )]
    pub topic: Option<i32>,

    /// Alias for --topic
    #[arg(
        long = "reply",
        conflicts_with = "topic",
        value_name = "ID",
        value_parser = clap::value_parser!(i32).range(0..)
    )]
    pub reply: Option<i32>,

    /// Range bounds (`start,end` for time/id; `count` for last)
    #[arg(
        short = 'i',
        long = "input",
        value_name = "INT",
        value_delimiter = ',',
        allow_negative_numbers = true
    )]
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
    #[arg(long = "with-content")]
    pub with_content: bool,

    /// Include raw message metadata in exported records
    #[arg(long = "raw")]
    pub raw: bool,

    /// Include text-only and non-media messages
    #[arg(long = "all")]
    pub all: bool,

    /// Use Telegram Takeout session
    #[arg(long = "takeout")]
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
    #[arg(long = "raw")]
    pub raw: bool,
}

#[derive(Debug, Args)]
pub struct BackupArgs {
    /// Destination backup file path, or a directory to write the default-named file into
    #[arg(
        short = 'd',
        long = "dst",
        value_name = "FILE|DIR",
        value_hint = ValueHint::FilePath
    )]
    pub dst: Option<PathBuf>,

    /// Encrypt backup archive using a passphrase (.backup.tdln.enc)
    #[arg(
        long = "passphrase",
        env = "TDLN_BACKUP_PASSPHRASE",
        hide_env_values = true,
        value_name = "PASSPHRASE"
    )]
    pub passphrase: Option<String>,

    /// Prompt for an encryption passphrase interactively
    #[arg(long = "encrypt")]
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
    #[arg(
        long = "passphrase",
        env = "TDLN_BACKUP_PASSPHRASE",
        hide_env_values = true,
        value_name = "PASSPHRASE"
    )]
    pub passphrase: Option<String>,
}

#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// Skip interactive confirmation and apply update immediately
    #[arg(short = 'y', long = "yes")]
    pub yes: bool,

    /// Check for available releases without downloading or replacing binary
    #[arg(long = "dry-run")]
    pub dry_run: bool,

    /// Target release tag (e.g. v1.2.3)
    #[arg(short = 'v', long = "version", value_name = "TAG")]
    pub version: Option<String>,

    /// Force reinstall even if current version matches latest, or replace a binary a package
    /// manager installed
    #[arg(short = 'f', long = "force")]
    pub force: bool,

    /// Turn the new-release notice after commands and in the TUI on or off (saved in the data
    /// directory)
    #[arg(
        long = "notify",
        value_enum,
        value_name = "on|off",
        conflicts_with_all = ["yes", "dry_run", "version", "force"]
    )]
    pub notify: Option<NotifySwitch>,
}

/// `tdln update --notify` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum NotifySwitch {
    On,
    Off,
}

#[derive(Debug, Args)]
pub struct ExtensionArgs {
    /// Preview extension action without modifying the filesystem
    #[arg(long = "dry-run", global = true)]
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
    #[arg(long = "force")]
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
    /// Optional SNTP server (host or host:port) to probe live
    #[arg(
        long = "ntp-probe",
        value_name = "HOST",
        value_hint = ValueHint::Hostname
    )]
    pub ntp_probe: Option<String>,

    /// Exit with status 1 when diagnostics report an unhealthy state
    #[arg(long = "strict")]
    pub strict: bool,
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
    /// Named ANSI colors on the terminal's own background
    #[value(alias = "ansi16", alias = "ansi256", alias = "truecolor")]
    Color,
    Mono,
}

#[cfg(feature = "tui")]
#[derive(Debug, Args)]
pub struct TuiArgs {
    /// Initial TUI view
    #[arg(long = "view", value_enum, value_name = "VIEW")]
    pub view: Option<TuiViewArg>,

    /// Directory that downloads queued from the TUI land in
    #[arg(
        short = 'd',
        long = "dir",
        env = "TDLN_DOWNLOAD_DIR",
        default_value = "downloads",
        value_name = "DIR",
        value_hint = ValueHint::DirPath
    )]
    pub dir: PathBuf,

    /// Disable mouse capture
    #[arg(long = "no-mouse")]
    pub no_mouse: bool,

    /// Skip the startup banner and other motion
    #[arg(long = "no-animation")]
    pub no_animation: bool,

    /// Terminal color palette mode
    #[arg(long = "color", value_enum, default_value_t = TuiColorArg::Auto, value_name = "MODE")]
    pub color: TuiColorArg,
}

#[derive(Debug, Clone, Default, Args)]
pub struct VersionArgs {
    /// Print the banner without its reveal animation
    #[arg(long = "no-animation")]
    pub no_animation: bool,
}
