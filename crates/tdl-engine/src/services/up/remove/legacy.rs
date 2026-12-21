//! Recovery for ordinary journals written before source directories were recorded.

use super::{
    JOURNAL_PREFIX, Journal, Recovery, RemovalOutcome, acquire_lock,
    checked::{inspect_staged, restored_source},
    entry_metadata, occupied_source, restore_parent, restore_source, unresolved_removal,
    verified_parent,
};
use crate::services::file_identity::{FileIdentity, OsIdentity};
use crate::services::plan::fingerprint;
use crate::services::up::{BatchMode, UploadRecovery, UploadSummary};
use crate::{CancelToken, EngineError, EngineHandle};
use std::path::{Path, PathBuf};

impl Journal {
    // An approved legacy restore may be interrupted on either side of the
    // rename. Never reinterpret a later occupant as an input to remove.
    pub(super) async fn restore_legacy(
        &self,
        source: PathBuf,
        staged: PathBuf,
        replacement: FileIdentity,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let parent = self.source_parent;
        let token = cancel.clone();
        tokio::task::spawn_blocking(move || {
            let dir = verified_parent(&source, parent)?;
            match restored_source(replacement, &source, &staged, &token)? {
                Recovery::Restore(_) => restore_source(&dir, &staged, &source),
                Recovery::PreviouslyRestored { linked: false } => Ok(()),
                _ => Err(occupied_source(&source, &staged)),
            }
        })
        .await
        .map_err(|e| EngineError::Io(e.to_string()))?
    }
}

fn missing_source(paths: &[PathBuf]) -> Option<PathBuf> {
    let [input] = paths else {
        return None;
    };
    if crate::disk::strip_trailing_for_lstat(input).as_os_str() != input.as_os_str()
        || !matches!(entry_metadata(input), Ok(None))
    {
        return None;
    }
    let path = std::path::absolute(input).ok()?;
    Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?))
}

fn inspect_stage(
    source: &Path,
    staged: PathBuf,
    identity: &FileIdentity,
    cancel: &CancelToken,
) -> Result<Option<(PathBuf, FileIdentity)>, EngineError> {
    let local = staged.with_extension("stage");
    if entry_metadata(source)?.is_some() || entry_metadata(&local)?.is_some() {
        return Err(EngineError::UnsafePath(unresolved_removal(source, &local)));
    }
    let Some(meta) = entry_metadata(&staged)? else {
        return Ok(None);
    };
    // An empty file may be a reservation left by the old rename fallback.
    if meta.is_file()
        && meta.len() != 0
        && let RemovalOutcome::Staged {
            restore: Some(file),
        } = inspect_staged(&staged, &meta, identity, cancel)?
    {
        return Ok(Some((staged, file)));
    }
    Err(EngineError::UnsafePath(unresolved_removal(source, &staged)))
}

#[derive(PartialEq, Eq)]
pub(super) struct LegacyCleanup {
    key: String,
    raw: String,
    parent: OsIdentity,
    restore: Option<(PathBuf, FileIdentity)>,
}

impl LegacyCleanup {
    // Require the caller to name the missing input. The adjacent temporary
    // name can move with the original directory, even when its path is reused.
    pub(super) async fn inspect(
        engine: &EngineHandle,
        paths: &[PathBuf],
        mode: BatchMode,
        cancel: &CancelToken,
    ) -> Result<Option<Self>, EngineError> {
        let Some(source) = missing_source(paths) else {
            return Ok(None);
        };
        let original = source.clone();
        let records = engine
            .storage()
            .filter_app_metadata_prefix(JOURNAL_PREFIX, move |key, raw| {
                let (source, journal) = Journal::parse(&key, &raw).ok()?;
                if source != original {
                    return None;
                }
                let staged = journal.legacy_stage(&key, &source)?;
                Some((key, raw, staged, journal.identity))
            })
            .await?;
        let Some((key, raw, staged, identity)) = records.into_iter().next() else {
            return Ok(None);
        };
        let token = cancel.clone();
        let result = tokio::task::spawn_blocking(move || {
            let dir = restore_parent(&source)?;
            let parent = OsIdentity::directory(&dir)?;
            let restore = inspect_stage(&source, staged, &identity, &token)?;
            verified_parent(&source, Some(parent))?;
            Ok(Self {
                key,
                raw,
                parent,
                restore,
            })
        })
        .await
        .map_err(|e| EngineError::Io(e.to_string()))?;
        match result {
            Err(EngineError::UnsafePath(_)) if mode != BatchMode::Snapshot => Ok(None),
            other => other.map(Some),
        }
    }

    pub(super) fn preview(
        &self,
        prefix: &str,
        original: &Path,
        recovery: &mut UploadRecovery,
    ) -> String {
        let binding = (&self.key, &self.raw, self.parent);
        let name = original.display().to_string();
        if let Some((path, replacement)) = &self.restore {
            recovery
                .restorations
                .insert(path.display().to_string(), name);
            fingerprint((prefix, binding, replacement))
        } else {
            recovery.unconfirmed_removals.push(name);
            fingerprint((prefix, binding))
        }
    }

    pub(super) async fn finish(
        mut self,
        engine: &EngineHandle,
        paths: &[PathBuf],
        summary: UploadSummary,
        cancel: &CancelToken,
    ) -> Result<UploadSummary, EngineError> {
        let _lock = acquire_lock(engine, cancel).await?;
        let changed = || EngineError::execution_change(serde_json::json!({"field":"cleanup_id"}));
        let current = Self::inspect(engine, paths, BatchMode::Preflight, cancel).await?;
        if current.as_ref() != Some(&self) {
            return Err(changed());
        }
        let storage = engine.storage();
        if let Some((stage, identity)) = self.restore {
            let (source, mut journal) = Journal::parse(&self.key, &self.raw)?;
            journal.source_parent = Some(self.parent);
            journal.restoring = Some(identity);
            journal.protect_quarantine();
            let intent = journal.encode()?;
            if !storage
                .replace_app_metadata_if(&self.key, &self.raw, &intent, tdl_core::now_unix_ms())
                .await?
            {
                return Err(changed());
            }
            self.raw = intent;
            journal
                .restore_legacy(source, stage, identity, cancel)
                .await?;
        }
        let result = match storage.delete_app_metadata_if(&self.key, &self.raw).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(changed()),
            Err(e) => Err(e.into()),
        };
        summary.finish(result)
    }
}
