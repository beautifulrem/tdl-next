//! Account, backup, update, extension, diagnostic, completion, TUI, and version clap argument structs.

use std::fmt;
use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum, ValueHint};

use super::args::{BackupPassphraseArgs, TableOutputArgs};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LoginTypeArg {
    #[value(alias = "DESKTOP")]
    Desktop,
    #[value(alias = "CODE")]
    Code,
    #[value(alias = "QR")]
    Qr,
}

#[derive(Args)]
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

impl fmt::Debug for LoginArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginArgs")
            .field("login_type", &self.login_type)
            .field("code_alias", &self.code_alias)
            .field("desktop", &self.desktop)
            .field("passcode", &self.passcode.as_ref().map(|_| "[REDACTED]"))
            .field("account_index", &self.account_index)
            .field("user_id", &self.user_id)
            .field("logout_desktop", &self.logout_desktop)
            .finish()
    }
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

#[derive(Debug, Args)]
pub struct AccountLsArgs {
    #[command(flatten)]
    pub format: TableOutputArgs,
}

#[derive(Debug, Args)]
pub struct LogoutArgs {
    /// Optional target namespace override (defaults to global -n/--ns)
    #[arg(value_name = "NAMESPACE")]
    pub namespace: Option<String>,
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

    #[command(flatten)]
    pub secret: BackupPassphraseArgs,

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

    #[command(flatten)]
    pub secret: BackupPassphraseArgs,

    /// Quarantine corrupted local database or vault files before restoring
    #[arg(long = "replace-corrupt")]
    pub replace_corrupt: bool,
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
