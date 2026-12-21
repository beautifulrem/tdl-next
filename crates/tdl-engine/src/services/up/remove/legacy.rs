//! Recovery for ordinary journals written before source directories were recorded.

use super::{
    JOURNAL_PREFIX, Journal, Recovery, RemovalOutcome, acquire_lock,
    checked::{inspect_staged, restored_source},
    entry_metadata, occupied_source, restore_parent, restore_source, unresolved_removal,
    verified_parent,
};
use crate::services::file_identity::{FileIdentity, OsIdentity};
use crate::services::plan::fingerprint;
use crate::services::up::{
    BatchMode, UploadBatchCtx, UploadIdemRecord, UploadOptions, UploadRecovery, UploadSummary,
    discover, plan,
};
use crate::{CancelToken, EngineError, EngineHandle};
use std::path::{Path, PathBuf};

impl Journal {
    // An approved legacy restore may be interrupted on either side of the
    // rename. Never reinterpret a later occupant as an input to remove.
    pub(super) async fn restore_legacy(
        &self,
        engine: &EngineHandle,
        source: PathBuf,
        staged: PathBuf,
        replacement: FileIdentity,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let parent = self.source_parent;
        let data = engine.config().app.data_dir.clone();
        let token = cancel.clone();
        tokio::task::spawn_blocking(move || {
            let dir = verified_parent(&source, parent)?;
            match restored_source(replacement, &source, &staged, &token)? {
                Recovery::Restore(_) => restore_source(&dir, &staged, &source),
                Recovery::PreviouslyRestored { linked } => {
                    if !linked && entry_metadata(&super::local_stage(&staged))?.is_none() {
                        return Ok(());
                    }
                    // A link-based restore can stop before retiring the alias.
                    // Verify it again in private staging, without moving the source.
                    let private = super::checked::private_dir(&data)?;
                    super::recover_ordinary(&source, &staged, &private, &replacement, None)
                }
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

// An ordinary retry has no approved plan. Require the exact single delivery
// receipt, including its original target, caption, file identity and digest.
pub(in crate::services::up) async fn retry(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    opts: &UploadOptions,
    cancel: &CancelToken,
) -> Result<Option<UploadSummary>, EngineError> {
    if opts.restart || opts.photo || !opts.include_exts.is_empty() || !opts.exclude_exts.is_empty()
    {
        return Ok(None);
    }
    let Some(record) = LegacyCleanup::inspect(engine, &opts.paths, ctx.mode, cancel).await? else {
        return Ok(None);
    };
    let (source, journal) = Journal::parse(&record.key, &record.raw)?;
    let batch = [discover::document(discover::DiscoveredFile {
        path: opts.paths[0].clone(),
        canon_path: source,
        identity: journal.identity,
    })?];
    let (_, _lock, receipts) = plan::batch_receipts(engine, ctx, &batch, ctx.mode, cancel).await?;
    let receipt = UploadIdemRecord::matching(receipts, &batch, true)?;
    if !receipt.is_some_and(|r| r.completed && r.source_identities == [journal.identity]) {
        return Ok(None);
    }
    let mut summary = UploadSummary {
        skipped_idempotent: 1,
        ..Default::default()
    };
    record.describe(&opts.paths[0], &mut summary.recovery);
    record
        .finish(engine, &opts.paths, summary, cancel)
        .await
        .map(Some)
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
                Some((key, raw, staged, journal))
            })
            .await?;
        let Some((key, raw, staged, journal)) = records.into_iter().next() else {
            return Ok(None);
        };
        let token = cancel.clone();
        let result = tokio::task::spawn_blocking(move || {
            let dir = match journal.source_parent {
                Some(parent) => verified_parent(&source, Some(parent))?,
                None => restore_parent(&source)?,
            };
            let parent = OsIdentity::directory(&dir)?;
            let restore = inspect_stage(&source, staged, &journal.identity, &token)?;
            if let Some(approved) = journal.restoring
                && restore.as_ref().map(|(_, file)| *file) != Some(approved)
            {
                return Err(EngineError::UnsafePath(
                    "staged replacement changed after approval".into(),
                ));
            }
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

    pub(super) fn describe(&self, original: &Path, recovery: &mut UploadRecovery) {
        let name = original.display().to_string();
        if let Some((path, _)) = &self.restore {
            recovery
                .restorations
                .insert(path.display().to_string(), name);
        } else {
            recovery.unconfirmed_removals.push(name);
        }
    }

    pub(super) fn cleanup_id(&self, prefix: &str) -> String {
        let binding = (&self.key, &self.raw, self.parent);
        match &self.restore {
            Some((_, replacement)) => fingerprint((prefix, binding, replacement)),
            None => fingerprint((prefix, binding)),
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
                .restore_legacy(engine, source, stage, identity, cancel)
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
