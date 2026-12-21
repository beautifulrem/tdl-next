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
use std::collections::{BTreeMap, HashSet, btree_map::Entry};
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
                    super::recover_ordinary(&source, &staged, &private, &replacement, None, &token)
                }
                _ => Err(occupied_source(&source, &staged)),
            }
        })
        .await
        .map_err(|e| EngineError::Io(e.to_string()))?
    }
}

pub(in crate::services::up) fn missing_source(input: &Path) -> Option<PathBuf> {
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

// Checked recovery requires an explicitly named file. Ordinary retries can
// also reconstruct missing members of a directory from delivery receipts.
async fn candidates(
    engine: &EngineHandle,
    paths: &[PathBuf],
    mode: BatchMode,
) -> Result<Vec<(String, String, discover::DiscoveredFile)>, EngineError> {
    let mut named = BTreeMap::new();
    let mut roots = Vec::new();
    for path in paths {
        if let Some(source) = missing_source(path) {
            named.insert(source, path.clone());
        } else if !mode.checked()
            && let Ok(meta) = crate::disk::strip_trailing_for_lstat(path).symlink_metadata()
            && !meta.is_symlink()
            && let Ok(canon) = path.canonicalize()
        {
            if meta.is_dir() {
                roots.push((canon, path.clone()));
            } else {
                named.insert(canon, path.clone());
            }
        }
    }
    if named.is_empty() && roots.is_empty() {
        return Ok(Vec::new());
    }
    engine
        .storage()
        .filter_app_metadata_prefix(JOURNAL_PREFIX, move |key, raw| {
            let (source, journal) = Journal::parse(&key, &raw).ok()?;
            journal.legacy_stage(&key, &source)?;
            let path = named.get(&source).cloned().or_else(|| {
                roots
                    .iter()
                    .find_map(|(dir, input)| Some(input.join(source.strip_prefix(dir).ok()?)))
            })?;
            Some((
                key,
                raw,
                discover::DiscoveredFile {
                    path,
                    canon_path: source,
                    identity: journal.identity,
                },
            ))
        })
        .await
        .map_err(Into::into)
}

// An ordinary retry has no approved plan. Only recover requested documents
// backed by an exact delivery receipt, including target, caption and digest.
pub(super) async fn retry(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    opts: &UploadOptions,
    summary: &mut UploadSummary,
    handled: &mut HashSet<PathBuf>,
    cancel: &CancelToken,
) -> Result<HashSet<String>, EngineError> {
    let mut deferred = HashSet::new();
    if opts.restart || opts.photo || !opts.include_exts.is_empty() || !opts.exclude_exts.is_empty()
    {
        return Ok(deferred);
    }
    let mut records = BTreeMap::new();
    let mut files = Vec::new();
    for (key, raw, file) in candidates(engine, &opts.paths, ctx.mode).await? {
        if let Entry::Vacant(entry) = records.entry(file.canon_path.clone()) {
            entry.insert((key, raw));
            files.push(discover::document(file)?);
        }
    }
    let mut batches = if ctx.group && files.len() > 1 {
        plan::take_previous_albums(engine, ctx, &mut files, &[], cancel).await?
    } else {
        Vec::new()
    };
    batches.extend(files.into_iter().map(|f| vec![f]));
    for batch in batches {
        let (_, _lock, receipts) =
            plan::batch_receipts(engine, ctx, &batch, ctx.mode, cancel).await?;
        let receipt = UploadIdemRecord::matching(receipts, &batch, true)?;
        if !receipt.is_some_and(|r| {
            r.completed
                && r.source_identities
                    .into_iter()
                    .eq(batch.iter().map(|i| i.file.identity))
        }) {
            continue;
        }
        for item in batch {
            let file = item.file;
            let (key, raw) = records
                .remove(&file.canon_path)
                .expect("one journal per input");
            if let Some(record) =
                LegacyCleanup::inspect_entry(key.clone(), raw, &file.path, ctx.mode, cancel).await?
            {
                record.finish(engine, &file.path, summary, cancel).await?;
                summary.skipped_idempotent += 1;
                handled.insert(file.canon_path);
            } else {
                // Only the normal sweep may remove a still-live album member.
                deferred.insert(key);
            }
        }
    }
    Ok(deferred)
}

impl LegacyCleanup {
    pub(super) async fn inspect(
        engine: &EngineHandle,
        paths: &[PathBuf],
        mode: BatchMode,
        cancel: &CancelToken,
    ) -> Result<Option<Self>, EngineError> {
        if paths.len() != 1 {
            return Ok(None);
        }
        let records = candidates(engine, paths, mode).await?;
        let Some((key, raw, file)) = records.into_iter().next() else {
            return Ok(None);
        };
        Self::inspect_entry(key, raw, &file.path, mode, cancel).await
    }

    async fn inspect_entry(
        key: String,
        raw: String,
        input: &Path,
        mode: BatchMode,
        cancel: &CancelToken,
    ) -> Result<Option<Self>, EngineError> {
        let (source, journal) = Journal::parse(&key, &raw)?;
        let Some(staged) = journal.legacy_stage(&key, &source) else {
            return Ok(None);
        };
        if missing_source(input).as_ref() != Some(&source) {
            return Ok(None);
        }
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
        input: &Path,
        summary: &mut UploadSummary,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let _lock = acquire_lock(engine, cancel).await?;
        let changed = || EngineError::execution_change(serde_json::json!({"field":"cleanup_id"}));
        let storage = engine.storage();
        let raw = storage
            .get_app_metadata(&self.key)
            .await?
            .ok_or_else(changed)?;
        if raw != self.raw {
            return Err(changed());
        }
        let current =
            Self::inspect_entry(self.key.clone(), raw, input, BatchMode::Preflight, cancel).await?;
        if current.as_ref() != Some(&self) {
            return Err(changed());
        }
        if let Some((stage, identity)) = self.restore.clone() {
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
        self.describe(input, &mut summary.recovery);
        if !storage.delete_app_metadata_if(&self.key, &self.raw).await? {
            return Err(changed());
        }
        Ok(())
    }
}
