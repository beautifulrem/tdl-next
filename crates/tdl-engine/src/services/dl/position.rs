//! Where `dl --chat --incremental` left off.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::sources::ChatHistory;
use super::{DownloadOptions, DownloadedItem};
use crate::services::plan::fingerprint;
use crate::transfer_lock::{ItemLock, acquire_item_lock, transfer_lock_path};
use crate::{CancelToken, EngineError, EngineHandle};

#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct ChatPosition {
    #[serde(skip)]
    key: String,
    /// Makes another run of the same chat and filters wait. A preview has none.
    #[serde(skip)]
    _lock: Option<ItemLock>,
    /// The newest message an earlier run listed.
    pub(super) last_id: i32,
    /// Messages up to `last_id` that were not downloaded.
    pub(super) pending: Vec<i32>,
}

impl ChatPosition {
    /// `--restart` starts again from the first message.
    pub(super) async fn load(
        engine: &EngineHandle,
        opts: &DownloadOptions,
        history: &ChatHistory,
        preview: bool,
        cancel: &CancelToken,
    ) -> Result<Self, EngineError> {
        // A run with other filters or another quality saved other files, so it has its own
        // position.
        let filters = fingerprint((
            &opts.include_exts,
            &opts.exclude_exts,
            &opts.mime_filters,
            opts.min_size,
            opts.max_size,
            opts.video_quality,
        ));
        let key = format!(
            "dl_position:{}:{}:{}:{}:{}:{filters}",
            opts.namespace,
            engine.session_owner().unwrap_or_default(),
            history.peer.kind.as_str(),
            history.peer.id,
            history.thread.unwrap_or_default(),
        );
        let lock = match transfer_lock_path(engine.storage(), engine.config()) {
            Some(base) if !preview => {
                let name = format!("tdln.position.{}.lock", fingerprint(&key));
                Some(acquire_item_lock(&base.with_file_name(name), cancel).await?)
            }
            _ => None,
        };
        let saved = if opts.restart {
            None
        } else {
            engine.storage().get_app_metadata(&key).await?
        };
        let position = match saved {
            Some(json) => serde_json::from_str(&json)
                .map_err(|e| EngineError::Storage(format!("invalid saved chat position: {e}")))?,
            None => Self::default(),
        };
        Ok(Self {
            key,
            _lock: lock,
            ..position
        })
    }

    /// Moves on to `newest_id`, and keeps the planned messages that did not complete for
    /// the next run.
    pub(super) async fn advance(
        mut self,
        engine: &EngineHandle,
        newest_id: i32,
        mut planned: Vec<i32>,
        completed: &[DownloadedItem],
    ) -> Result<(), EngineError> {
        let completed: HashSet<i32> = completed.iter().map(|item| item.message_id).collect();
        planned.retain(|id| !completed.contains(id));
        self.last_id = self.last_id.max(newest_id);
        self.pending = planned;
        let json = serde_json::to_string(&self)
            .map_err(|e| EngineError::Storage(format!("encode chat position: {e}")))?;
        engine
            .storage()
            .save_app_metadata(&self.key, &json, tdl_core::now_unix_ms())
            .await?;
        Ok(())
    }
}
