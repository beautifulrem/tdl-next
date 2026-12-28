//! Transfer and chat subcommand clap argument structs.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum, ValueHint};

use super::args::{ExtFilterArgs, TableOutputArgs};

// Clap validates these relations but does not expose them through its reflection API.
#[cfg(feature = "serve")]
pub(crate) const PORT_REQUIRES: [&str; 1] = ["serve"];
pub(crate) const CHAT_REQUIRES: [&str; 1] = ["chat"];
pub(crate) const WATCH_REQUIRES: [&str; 1] = ["incremental"];
pub(crate) const UPLOAD_PLAN_REQUIRES: [&str; 1] = ["dry_run"];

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

    /// Download all media of this chat: username, ID, user:ID, or URL
    #[arg(
        short = 'c',
        long = "chat",
        allow_negative_numbers = true,
        value_name = "CHAT",
        conflicts_with_all = ["urls", "files"]
    )]
    pub chat: Option<String>,

    /// Only this forum topic, or the comments on this channel post (requires --chat)
    // A conflicting flag can waive clap's requirement for --chat.
    #[arg(
        long = "topic",
        requires_all = CHAT_REQUIRES,
        conflicts_with_all = ["urls", "files"],
        value_name = "ID",
        value_parser = clap::value_parser!(i32).range(1..)
    )]
    pub topic: Option<i32>,

    /// Only messages added since the last run with the same options, and unfinished ones (requires --chat)
    // A conflicting flag can waive clap's requirement for --chat.
    #[arg(
        long = "incremental",
        requires_all = CHAT_REQUIRES,
        conflicts_with_all = ["urls", "files"]
    )]
    pub incremental: bool,

    /// Keep running and look for new messages this often (requires --incremental)
    // A conflicting flag can waive clap's requirement for --incremental.
    #[arg(
        long = "watch",
        requires_all = WATCH_REQUIRES,
        conflicts_with_all = ["urls", "files", "dry_run", "expect_plan", "restart"],
        value_name = "SECONDS",
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    pub watch: Option<u64>,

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

    #[command(flatten)]
    pub ext_filter: ExtFilterArgs,

    /// Filter by MIME type prefix (e.g. image/, video/mp4)
    #[arg(long = "mime", value_name = "MIME", value_delimiter = ',')]
    pub mime: Vec<String>,

    /// Minimum media size in bytes
    #[arg(long = "min-size", value_name = "BYTES", allow_negative_numbers = true, value_parser = super::parse_count::<u64>)]
    pub min_size: Option<u64>,

    /// Maximum media size in bytes
    #[arg(long = "max-size", value_name = "BYTES", allow_negative_numbers = true, value_parser = super::parse_count::<u64>)]
    pub max_size: Option<u64>,

    /// Prefer this quality of videos that Telegram converted (e.g. 720p)
    #[arg(long = "video-quality", value_name = "QUALITY", value_parser = super::parse_video_quality)]
    pub video_quality: Option<u32>,

    /// Rewrite file extension based on detected content MIME type
    #[arg(long = "rewrite-ext")]
    pub rewrite_ext: bool,

    /// Skip files whose size/name already matches an existing file
    #[arg(long = "skip-same")]
    pub skip_same: bool,

    /// Schedule downloads across chats in descending message ID order
    #[arg(long = "desc")]
    pub desc: bool,

    /// Use Telegram Takeout session
    #[arg(long = "takeout")]
    pub takeout: bool,

    /// Automatically expand grouped media albums
    #[arg(long = "group")]
    pub group: bool,

    /// Explicitly request the default behavior: resume incomplete downloads
    #[arg(long = "continue", conflicts_with = "restart")]
    pub continue_resume: bool,

    /// Restart downloads from scratch
    #[arg(long = "restart", conflicts_with = "continue_resume")]
    pub restart: bool,

    /// Overwrite existing destination files
    #[arg(long = "overwrite")]
    pub overwrite: bool,

    /// Preview resolved destinations and conflicts without downloading anything
    #[arg(long, conflicts_with = "takeout")]
    pub dry_run: bool,

    /// Stop before downloading unless a fresh preview matches this saved JSON dry run
    #[arg(long, value_name = "FILE", value_hint = ValueHint::FilePath, conflicts_with_all = ["dry_run", "takeout"])]
    pub expect_plan: Option<PathBuf>,

    /// Stream JSON Lines progress and errors on stderr (defaults stdout to --jsonl)
    #[arg(long, conflicts_with = "dry_run")]
    pub progress_jsonl: bool,

    /// Serve resolved media over authenticated localhost HTTP byte-range server
    #[cfg(feature = "serve")]
    #[arg(
        long = "serve",
        conflicts_with_all = [
            "chat",
            "topic",
            "incremental",
            "watch",
            "include",
            "exclude",
            "mime",
            "min_size",
            "max_size",
            "video_quality",
            "rewrite_ext",
            "skip_same",
            "desc",
            "group",
            "continue_resume",
            "restart",
            "overwrite",
            "dry_run",
            "expect_plan",
            "progress_jsonl",
        ]
    )]
    pub serve: bool,

    /// Port for `--serve` HTTP server (bound to 127.0.0.1)
    #[cfg(feature = "serve")]
    #[arg(
        long = "port",
        requires_all = PORT_REQUIRES,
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

    /// Target chat username, ID, user:ID, or URL (defaults to Saved Messages)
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
        requires_all = CHAT_REQUIRES,
        value_name = "ID",
        value_parser = clap::value_parser!(i32).range(0..)
    )]
    pub topic: Option<i32>,

    #[command(flatten)]
    pub ext_filter: ExtFilterArgs,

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

    /// Preview planned batches without uploading or sending anything
    #[arg(long)]
    pub dry_run: bool,

    /// Hash files and thumbnails and print a JSON plan for --expect-plan (requires --dry-run)
    // A conflicting flag can waive clap's requirement for --dry-run.
    #[arg(long, requires_all = UPLOAD_PLAN_REQUIRES, conflicts_with_all = ["expect_plan", "progress_jsonl"])]
    pub plan: bool,

    /// Stop before uploading or removing files unless a fresh preview matches this saved plan
    #[arg(long, value_name = "FILE", value_hint = ValueHint::FilePath, conflicts_with = "dry_run")]
    pub expect_plan: Option<PathBuf>,

    /// Stream JSON Lines progress and errors on stderr (defaults stdout to --jsonl)
    #[arg(long, conflicts_with = "dry_run")]
    pub progress_jsonl: bool,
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

    /// Destination peer username, ID, user:ID, or URL (defaults to Saved Messages)
    #[arg(long = "to", allow_negative_numbers = true, value_name = "PEER")]
    pub to: Option<String>,

    /// Forum topic / reply thread ID in destination chat
    #[arg(
        long = "topic",
        value_name = "ID",
        value_parser = clap::value_parser!(i32).range(0..)
    )]
    pub topic: Option<i32>,

    /// Replace text with Telegram HTML and clone. Blank edits keep the original text and mode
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

    /// Stop before sending unless a fresh preview matches this saved JSON dry run
    #[arg(long, value_name = "FILE", value_hint = ValueHint::FilePath, conflicts_with = "dry_run")]
    pub expect_plan: Option<PathBuf>,

    /// Forward only the specified messages, sending each separately without expanding albums
    #[arg(long = "single")]
    pub single: bool,

    /// Forward across chats by descending message ID, grouping albums unless --single is set
    #[arg(long = "desc")]
    pub desc: bool,

    /// Drop original author attribution when forwarding
    #[arg(long = "drop-author")]
    pub drop_author: bool,

    /// Drop media captions (direct forwards also require --drop-author)
    #[arg(long = "drop-captions")]
    pub drop_captions: bool,

    /// Stream JSON Lines progress and errors on stderr (defaults stdout to --jsonl)
    #[arg(long, conflicts_with = "dry_run")]
    pub progress_jsonl: bool,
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
    /// List only chats whose name or username contains this text, ignoring case
    #[arg(long = "name", value_name = "TEXT")]
    pub name: Option<String>,

    /// List at most this many chats
    #[arg(long = "max", value_name = "N")]
    pub max: Option<std::num::NonZeroUsize>,

    #[command(flatten)]
    pub format: TableOutputArgs,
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
    /// Target chat username, numeric ID, user:ID, or URL (defaults to Saved Messages)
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

    /// Output JSON file path, or `-` for stdout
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
    /// Target chat username, numeric ID, user:ID, or URL
    #[arg(
        short = 'c',
        long = "chat",
        allow_negative_numbers = true,
        value_name = "CHAT"
    )]
    pub chat: Option<String>,

    /// Output JSON file path, or `-` for stdout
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
