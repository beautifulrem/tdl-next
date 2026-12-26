mod atomic_json;
mod export;
mod users;

use serde::{Deserialize, Serialize};
use tdl_protocol::{PeerIdKind, ProtocolError};

pub(crate) use export::export_chat;
pub use export::{ChatExportOptions, ChatExportSummary, ChatExportType};
pub(crate) use users::export_users;
pub use users::{ChatUsersOptions, ChatUsersSummary};

use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::services::{chat_allowed, chat_target, retry_rpc, retry_rpc_raw};

/// Forum topic descriptor returned by `list_chats`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTopicRecord {
    pub id: i32,
    pub title: String,
}

/// Dialog descriptor returned by `EngineHandle::list_chats`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatDialogRecord {
    pub id: i64,
    /// An unambiguous value accepted by `--chat` and `--to`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target: String,
    #[serde(rename = "type")]
    pub dialog_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub visible_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topics: Vec<ChatTopicRecord>,
    /// Set only when Telegram could not return this forum's topics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topics_error: Option<String>,
}

fn fold_name(text: &str) -> String {
    // Both forms of lowercase sigma must also match a search inside a word.
    text.chars()
        .flat_map(char::to_lowercase)
        .map(|ch| if ch == 'ς' { 'σ' } else { ch })
        .collect()
}

fn name_matches(title: &str, username: &str, folded: &str) -> bool {
    // A basic group has "-" in place of a username.
    fold_name(title).contains(folded) || (username != "-" && fold_name(username).contains(folded))
}

#[test]
fn name_matches_names_and_real_usernames() {
    assert!(name_matches("Family", "-", "fam"));
    assert!(!name_matches("Family", "-", "-"));
    assert!(name_matches("Family-Friends", "-", "-"));
    assert!(name_matches("News", "Daily_News", "daily_"));
    assert!(name_matches("ΟΔΟΣ", "", &fold_name("Σ")));
    assert!(name_matches("ΟΣ", "", &fold_name("ος")));
    assert!(!name_matches("News", "", "family"));
}

pub(crate) async fn list_chats(
    engine: &EngineHandle,
    name: Option<&str>,
    max: Option<usize>,
    cancel: &CancelToken,
) -> Result<Vec<ChatDialogRecord>, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }

    let dialogs = retry_rpc(engine, None, cancel, || engine.backend().list_dialogs()).await?;
    let name = name.map(fold_name);
    let mut out = Vec::new();

    for d in dialogs {
        if max == Some(out.len()) {
            break;
        }
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        if !chat_allowed(engine, d.peer.kind, d.peer.id) {
            continue;
        }

        let (dialog_type, username) = match d.peer.kind {
            PeerIdKind::User => ("private".to_string(), d.username.unwrap_or_default()),
            PeerIdKind::Chat => ("group".to_string(), "-".to_string()),
            PeerIdKind::Channel => {
                let kind = if d.is_broadcast {
                    "channel"
                } else if d.is_megagroup {
                    "group"
                } else {
                    "unknown"
                };
                (kind.to_string(), d.username.unwrap_or_default())
            }
        };

        if let Some(text) = &name
            && !name_matches(&d.title, &username, text)
        {
            continue;
        }

        let mut topics_error = None;
        let topics = if d.is_forum {
            match retry_rpc_raw(engine, None, cancel, || {
                engine.backend().list_forum_topics(&d.peer)
            })
            .await?
            {
                Ok(ts) => ts
                    .into_iter()
                    .map(|t| ChatTopicRecord {
                        id: t.id,
                        title: t.title,
                    })
                    .collect(),
                Err(ProtocolError::NotFound(msg) | ProtocolError::PermissionDenied(msg)) => {
                    let warning = tdl_core::text::sanitize_single_line(&format!(
                        "unable to list forum topics for dialog {} ('{}'): {msg}",
                        d.peer.id, d.title
                    ));
                    engine.bus().warn(warning.clone());
                    topics_error = Some(warning);
                    Vec::new()
                }
                Err(err) => return Err(EngineError::from(err)),
            }
        } else {
            Vec::new()
        };

        let record = ChatDialogRecord {
            id: d.peer.id,
            target: chat_target(d.peer.kind, d.peer.id),
            dialog_type,
            visible_name: d.title,
            username,
            topics,
            topics_error,
        };

        out.push(record);
    }

    Ok(out)
}

/// Formats dialogs as a fixed-width table with a copyable target column.
///
/// Columns are padded by terminal display width, so CJK and emoji titles stay aligned,
/// and untrusted titles are sanitized for single-line display.
pub fn format_chats_table(dialogs: &[ChatDialogRecord]) -> String {
    use std::fmt::Write as _;
    use tdl_core::text::{pad_to_width, sanitize_single_line};

    let or_dash = |s: &str| {
        if s.is_empty() {
            "-".to_string()
        } else {
            s.to_string()
        }
    };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<12} {:<8} {:<20} {:<20} {:<20} Topics",
        "ID", "Type", "VisibleName", "Username", "Target"
    );
    for d in dialogs {
        let topics_str = if d.topics.is_empty() {
            "-".to_string()
        } else {
            d.topics
                .iter()
                .map(|t| format!("{}:{}", t.id, sanitize_single_line(&t.title)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let _ = writeln!(
            out,
            "{:<12} {:<8} {} {} {:<20} {}",
            d.id,
            d.dialog_type,
            pad_to_width(&or_dash(&d.visible_name), 20),
            pad_to_width(&or_dash(&d.username), 20),
            sanitize_single_line(&or_dash(&d.target)),
            topics_str
        );
    }
    out
}

/// Formats dialogs as JSON array.
pub fn format_chats_json(dialogs: &[ChatDialogRecord]) -> Result<String, EngineError> {
    super::format_json_pretty(dialogs, "chat list")
}

/// Formats dialogs as JSONL (one JSON object per line).
pub fn format_chats_jsonl(dialogs: &[ChatDialogRecord]) -> Result<String, EngineError> {
    super::format_jsonl(dialogs, "chat")
}
