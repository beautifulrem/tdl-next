//! Recovery for ordinary journals written before source directories were recorded.

use super::{
    JOURNAL_PREFIX, Journal, Recovery, RemovalOutcome, StagedEntry,
    checked::{cleanup_changed, inspect_staged, restored_source},
    entry_metadata, recovery_parent, restore_into, restore_parent, unresolved_removal,
    verified_parent,
};
use crate::services::ExtensionFilter;
use crate::services::file_identity::{FileIdentity, OsIdentity};
use crate::services::plan::fingerprint;
use crate::services::up::{
    BatchMode, UploadBatchCtx, UploadIdemRecord, UploadOptions, UploadRecovery, UploadSummary,
    discover, plan,
};
use crate::{CancelToken, EngineError, EngineHandle};
use std::collections::{BTreeMap, HashMap, HashSet, btree_map::Entry};
use std::path::{Component, Path, PathBuf};

impl Journal {
    pub(super) fn report_missing(
        &self,
        key: &str,
        source: &Path,
        input: &Path,
        recovery: &mut UploadRecovery,
    ) -> Result<bool, EngineError> {
        let Some(stage) = self.legacy_stage(key, source) else {
            return Ok(false);
        };
        if self.source_parent.is_some()
            || missing_source(input).as_deref() != Some(source)
            || entry_metadata(&stage.with_extension("stage"))?.is_some()
        {
            return Ok(false);
        }
        let name = input.display().to_string();
        if entry_metadata(&stage)?.is_some() {
            recovery
                .blocked_restorations
                .insert(stage.display().to_string(), name);
        } else {
            recovery.unconfirmed_removals.push(name);
        }
        Ok(true)
    }

    // A recorded restore may be interrupted on either side of the
    // rename. Never reinterpret a later occupant as an input to remove.
    pub(super) async fn restore_recorded(
        &self,
        engine: &EngineHandle,
        source: PathBuf,
        staged: PathBuf,
        expected: Option<Recovery>,
        cancel: &CancelToken,
    ) -> Result<RemovalOutcome, EngineError> {
        let replacement = self.restoring.ok_or_else(cleanup_changed)?;
        let parent = self.source_parent;
        let data = engine.config().app.data_dir.clone();
        let token = cancel.clone();
        tokio::task::spawn_blocking(move || {
            let dir = verified_parent(&source, parent)?;
            let private = super::checked::private_dir(&data)?;
            let adjacent = super::ordinary_stage(&source, &staged, &private)? != staged;
            let restore = |stage: &StagedEntry<'_>| {
                let action = recorded_action(replacement, &source, stage, &token)?;
                if expected.as_ref().is_some_and(|planned| *planned != action) {
                    return Err(cleanup_changed());
                }
                match action {
                    Recovery::Restore(_) => restore_into(&dir, stage, &source),
                    Recovery::PreviouslyRestored { linked } => {
                        if linked && adjacent {
                            // Move the adjacent alias into private staging before unlinking.
                            super::recover_ordinary(
                                &source,
                                &staged,
                                &private,
                                &replacement,
                                None,
                                &token,
                            )?;
                        } else if linked {
                            stage.remove_ordinary(&replacement)?;
                        }
                        verified_parent(&source, parent)?;
                        Ok(RemovalOutcome::PreviouslyRestored)
                    }
                    _ => Ok(RemovalOutcome::BlockedRestore),
                }
            };
            if adjacent {
                restore(&StagedEntry::adjacent(&staged, &dir)?)
            } else {
                super::with_staging(&staged, &private, restore)
            }
        })
        .await
        .map_err(|e| EngineError::Io(e.to_string()))?
    }
}

fn recorded_action(
    identity: FileIdentity,
    source: &Path,
    stage: &StagedEntry<'_>,
    cancel: &CancelToken,
) -> Result<Recovery, EngineError> {
    let staged = stage.path;
    let mut action = restored_source(identity, source, stage, cancel);
    // Cleanup can stop after moving the adjacent link into private staging.
    // Include that link in the same decision at preview and execution.
    if let Ok(Recovery::PreviouslyRestored { linked }) = &mut action
        && source.parent() == staged.parent()
        && entry_metadata(&staged.with_extension("stage"))?.is_some()
    {
        let local = super::local_stage(staged);
        let entry = StagedEntry {
            path: &local,
            dir: restore_parent(&local)?,
        };
        if let Some(meta) = entry.metadata()? {
            if *linked || !entry.same_file(&identity, &meta)? {
                return Err(super::checked::changed_quarantine(&local));
            }
            *linked = true;
        }
    }
    action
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

pub(super) fn stage_missing(stage: &Path) -> Result<bool, EngineError> {
    Ok(entry_metadata(stage)?.is_none()
        && entry_metadata(&stage.with_extension("stage"))?.is_none())
}

fn inspect_stage(
    source: &Path,
    stage: &StagedEntry<'_>,
    identity: &FileIdentity,
    cancel: &CancelToken,
) -> Result<Option<Recovery>, EngineError> {
    let staged = stage.path;
    let local = staged.with_extension("stage");
    if entry_metadata(source)?.is_some() || entry_metadata(&local)?.is_some() {
        return Err(EngineError::UnsafePath(unresolved_removal(source, &local)));
    }
    let Some(meta) = stage.metadata()? else {
        return Ok(None);
    };
    // An empty file may be a reservation left by the old rename fallback.
    if meta.is_file()
        && meta.len() != 0
        && let RemovalOutcome::Staged {
            restore: Some(file),
        } = inspect_staged(stage, &meta, identity, cancel)?
    {
        return Ok(Some(Recovery::Restore(file)));
    }
    Err(EngineError::UnsafePath(unresolved_removal(source, staged)))
}

#[derive(PartialEq, Eq)]
pub(super) struct LegacyCleanup {
    key: String,
    raw: String,
    input: PathBuf,
    parent: Option<OsIdentity>,
    staged: PathBuf,
    action: Option<Recovery>,
}

// Keep both the requested spelling and the canonical name used by receipts.
pub(super) struct Inputs {
    named: BTreeMap<PathBuf, PathBuf>,
    thumbnails: HashSet<PathBuf>,
    roots: Vec<(PathBuf, PathBuf)>,
    extensions: ExtensionFilter,
}

impl Inputs {
    fn new(opts: &UploadOptions) -> Result<Self, EngineError> {
        let mut named = BTreeMap::new();
        let mut roots = Vec::new();
        for path in &opts.paths {
            let input = crate::disk::strip_trailing_for_lstat(path);
            let absolute = std::path::absolute(path)?;
            if let Ok(meta) = input.symlink_metadata()
                && !meta.is_symlink()
                && let Ok(canon) = path.canonicalize()
            {
                if meta.is_dir() {
                    roots.push((canon, path.clone()));
                    continue;
                }
                named.insert(canon, path.clone());
            } else if input.as_os_str() != path.as_os_str() {
                continue;
            } else if let Some(dir) = absolute.ancestors().skip(1).find(|p| p.is_dir())
                && let Ok(root) = dir.canonicalize()
                && let Ok(relative) = absolute.strip_prefix(dir)
            {
                // Resolve only the existing directory prefix, never a leaf symlink.
                named.insert(root.join(relative), path.clone());
            }
            // Also match the name recorded before a parent was redirected.
            // A ".." after a symlink refers to the target's parent.
            let mut recorded = PathBuf::new();
            for part in absolute.components() {
                match part {
                    Component::ParentDir if recorded.is_symlink() => {
                        recorded.push(part);
                        recorded = recorded.canonicalize().unwrap_or(recorded);
                    }
                    Component::ParentDir if recorded.is_dir() => {
                        recorded.pop();
                    }
                    _ => recorded.push(part),
                }
            }
            named.entry(recorded).or_insert_with(|| path.clone());
        }
        let extensions = ExtensionFilter::new(&opts.include_exts, &opts.exclude_exts)?;
        // A filtered explicit path can still be selected through a directory.
        named.retain(|_, path| extensions.matches(&path.to_string_lossy()));
        let thumbnails = named
            .keys()
            .flat_map(|file| discover::thumbnail_paths(file))
            .collect();
        Ok(Self {
            named,
            thumbnails,
            roots,
            extensions,
        })
    }

    pub(super) async fn load(
        engine: &EngineHandle,
        opts: &UploadOptions,
        cancel: &CancelToken,
    ) -> Result<Self, EngineError> {
        let mut inputs = Self::new(opts)?;
        if inputs.roots.is_empty() || matches!(inputs.extensions, ExtensionFilter::All) {
            return Ok(inputs);
        }
        // Keep only journal names under the filtered roots. A short thumb
        // needs evidence of the media extension before it can be selected.
        let roots: Vec<_> = inputs.roots.iter().map(|(dir, _)| dir.clone()).collect();
        let names = engine
            .storage()
            .filter_app_metadata_prefix(JOURNAL_PREFIX, move |key, raw| {
                let (source, _) = legacy_source(&key, &raw)?;
                roots
                    .iter()
                    .any(|dir| source.starts_with(dir))
                    .then_some(source)
            })
            .await?;
        let (mut thumbs, documents): (HashSet<_>, HashSet<_>) =
            names.into_iter().partition(|p| is_thumbnail(p));
        for file in documents {
            inputs.index_document(file, &thumbs);
        }
        thumbs.retain(|path| inputs.find(path).is_none());
        if thumbs.is_empty() {
            return Ok(inputs);
        }
        let token = cancel.clone();
        tokio::task::spawn_blocking(move || inputs.index_siblings(thumbs, &token))
            .await
            .map_err(|e| EngineError::Io(e.to_string()))?
    }

    fn index_document(&mut self, path: PathBuf, pending: &HashSet<PathBuf>) {
        let thumb = path.with_extension("thumb");
        if pending.contains(&thumb) && self.extensions.matches(&path.to_string_lossy()) {
            self.thumbnails.insert(thumb);
        }
    }

    fn index_siblings(
        mut self,
        pending: HashSet<PathBuf>,
        cancel: &CancelToken,
    ) -> Result<Self, EngineError> {
        let mut seen = HashSet::new();
        for thumb in &pending {
            let Some(parent) = thumb.parent().filter(|p| seen.insert(*p)) else {
                continue;
            };
            let Ok(dir) = restore_parent(thumb) else {
                continue;
            };
            let Ok(entries) = dir.entries() else { continue };
            for entry in entries.flatten() {
                if cancel.is_cancelled() {
                    return Err(EngineError::Canceled);
                }
                let path = parent.join(entry.file_name());
                if !is_thumbnail(&path) && entry.file_type().is_ok_and(|kind| kind.is_file()) {
                    self.index_document(path, &pending);
                }
            }
        }
        Ok(self)
    }

    pub(super) fn find(&self, source: &Path) -> Option<PathBuf> {
        if let Some(path) = self.named.get(source) {
            return Some(path.clone());
        }
        let path = self.roots.iter().find_map(|(dir, input)| {
            let relative = source.strip_prefix(dir).ok()?;
            let mut path = input.clone();
            path.extend(relative);
            Some(path)
        });
        path.filter(|p| {
            let name = p.to_string_lossy();
            let selected = self.extensions.matches(&name);
            // A directory retry can have only clip.bin.thumb left in the
            // journal. Its media name still identifies the selected extension.
            if let Some(media) = name.strip_suffix(".thumb") {
                match self.extensions {
                    ExtensionFilter::Include(_) => selected || self.extensions.matches(media),
                    ExtensionFilter::Exclude(_) => {
                        selected
                            && Path::new(media).extension().is_some()
                            && self.extensions.matches(media)
                    }
                    ExtensionFilter::All => true,
                }
            } else {
                selected
            }
        })
        .or_else(|| self.thumbnails.contains(source).then(|| source.to_owned()))
    }
}

// Sidecars have their own removal journals, but no separate delivery.
pub(super) fn is_thumbnail(source: &Path) -> bool {
    source.extension().is_some_and(|ext| ext == "thumb")
}

fn legacy_source(key: &str, raw: &str) -> Option<(PathBuf, FileIdentity)> {
    let (source, journal) = Journal::parse(key, raw).ok()?;
    journal.legacy_stage(key, &source)?;
    Some((source, journal.identity))
}

async fn candidates(
    engine: &EngineHandle,
    opts: &UploadOptions,
    cancel: &CancelToken,
) -> Result<Vec<(String, String, discover::DiscoveredFile)>, EngineError> {
    let inputs = Inputs::load(engine, opts, cancel).await?;
    if inputs.named.is_empty() && inputs.roots.is_empty() {
        return Ok(Vec::new());
    }
    engine
        .storage()
        .filter_app_metadata_prefix(JOURNAL_PREFIX, move |key, raw| {
            let (source, identity) = legacy_source(&key, &raw)?;
            let path = inputs.find(&source)?;
            Some((
                key,
                raw,
                discover::DiscoveredFile {
                    path,
                    canon_path: source,
                    identity,
                },
            ))
        })
        .await
        .map_err(Into::into)
}

// Use receipts only to avoid resending and to report unresolved cleanup.
// The parent of a missing file can have been replaced since delivery.
pub(super) async fn confirmed_inputs(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    opts: &UploadOptions,
    cancel: &CancelToken,
) -> Result<HashMap<String, (String, PathBuf)>, EngineError> {
    let mut confirmed = HashMap::new();
    if opts.restart || opts.photo || !opts.include_exts.is_empty() || !opts.exclude_exts.is_empty()
    {
        return Ok(confirmed);
    }
    let mut records = BTreeMap::new();
    let mut files = Vec::new();
    for (key, raw, file) in candidates(engine, opts, cancel).await? {
        if is_thumbnail(&file.canon_path) {
            continue;
        }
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
            confirmed.insert(key, (raw, file.path));
        }
    }
    Ok(confirmed)
}

impl LegacyCleanup {
    pub(super) async fn inspect(
        engine: &EngineHandle,
        opts: &UploadOptions,
        mode: BatchMode,
        reserved: &HashSet<&Path>,
        cancel: &CancelToken,
    ) -> Result<Vec<Self>, EngineError> {
        let mut rows = candidates(engine, opts, cancel).await?;
        rows.retain(|(_, _, file)| !reserved.contains(file.canon_path.as_path()));
        let legacy_only = reserved.is_empty();
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let token = cancel.clone();
        tokio::task::spawn_blocking(move || {
            let mut records = BTreeMap::new();
            for (key, raw, file) in rows {
                if token.is_cancelled() {
                    return Err(EngineError::Canceled);
                }
                let Entry::Vacant(slot) = records.entry(file.canon_path) else {
                    continue;
                };
                match Self::inspect_entry(key, raw, file.path, &token) {
                    Ok(Some(record)) => {
                        slot.insert(record);
                    }
                    Ok(None) => {}
                    Err(EngineError::UnsafePath(_)) if mode == BatchMode::Preflight => {}
                    Err(err) => return Err(err),
                }
            }
            // Preserve the original diagnostic if no independent work is available.
            let mut actions = records.values().map(|r| &r.action);
            if legacy_only
                && mode == BatchMode::Snapshot
                && let Some(Some(Recovery::BlockedStage(reason))) = actions.next()
                && actions.all(|action| matches!(action, Some(Recovery::BlockedStage(_))))
            {
                return Err(EngineError::UnsafePath(reason.clone()));
            }
            Ok(records.into_values().collect())
        })
        .await
        .map_err(|e| EngineError::Io(e.to_string()))?
    }

    // Only a cleanup plan can bind an unrecorded parent. Include the open
    // directory and staged bytes in the approval, and recheck both under lock.
    fn inspect_entry(
        key: String,
        raw: String,
        input: PathBuf,
        cancel: &CancelToken,
    ) -> Result<Option<Self>, EngineError> {
        let (source, journal) = Journal::parse(&key, &raw)?;
        let source = source.as_path();
        let staged = journal.ordinary_quarantine()?;
        let mut parent = journal.source_parent;
        let action = if let Some(approved) = journal.restoring {
            journal
                .inspect_restore(source, cancel, |dir| {
                    recorded_action(
                        approved,
                        source,
                        &StagedEntry::adjacent(&staged, dir)?,
                        cancel,
                    )
                })
                .map(|(action, _)| Some(action))
        } else {
            match restore_parent(source) {
                Err(EngineError::UnsafePath(_)) => Ok(Some(Recovery::BlockedParent)),
                Err(error) => return Err(error),
                Ok(_) if missing_source(&input).as_deref() != Some(source) => {
                    if entry_metadata(source)?.is_none() || stage_missing(&staged)? {
                        return Ok(None);
                    }
                    Ok(Some(Recovery::BlockedRestore))
                }
                Ok(dir) => {
                    parent = Some(OsIdentity::directory(&dir)?);
                    let entry = StagedEntry::adjacent(&staged, &dir)?;
                    let inspected = inspect_stage(source, &entry, &journal.identity, cancel);
                    if matches!(inspected, Ok(_) | Err(EngineError::Io(_)))
                        && recovery_parent(source, parent)?.is_none()
                    {
                        Ok(Some(Recovery::BlockedParent))
                    } else {
                        inspected
                    }
                }
            }
        };
        let action = match action {
            Err(EngineError::UnsafePath(reason)) => Some(Recovery::BlockedStage(reason)),
            other => other?,
        };
        Ok(Some(Self {
            key,
            raw,
            input,
            parent,
            staged,
            action,
        }))
    }

    pub(super) fn describe(&self, recovery: &mut UploadRecovery) {
        let name = self.input.display().to_string();
        if let Some(Recovery::PreviouslyRestored { .. }) = self.action {
            recovery.previously_restored_files.push(name);
        } else if let Some(action) = &self.action {
            let paths = if action.blocked() {
                &mut recovery.blocked_restorations
            } else {
                &mut recovery.restorations
            };
            paths.insert(self.staged.display().to_string(), name);
        } else {
            recovery.unconfirmed_removals.push(name);
        }
    }

    pub(super) fn cleanup_id(&self, prefix: &str) -> String {
        let binding = (&self.key, &self.raw, self.parent);
        match &self.action {
            Some(Recovery::Restore(replacement)) => fingerprint((prefix, binding, replacement)),
            Some(action) => fingerprint((prefix, binding, action)),
            None => fingerprint((prefix, binding)),
        }
    }

    pub(super) async fn finish(
        self,
        engine: &EngineHandle,
        summary: &mut UploadSummary,
        cancel: &CancelToken,
    ) -> Result<Option<EngineError>, EngineError> {
        let Some(blocked) = self.action.as_ref().filter(|action| action.blocked()) else {
            self.apply(engine, summary, cancel).await?;
            return Ok(None);
        };
        // A different cleanup may have run since we locked the journal.
        // A newly vacant destination needs a fresh approval.
        let raw = engine
            .storage()
            .get_app_metadata(&self.key)
            .await?
            .filter(|raw| *raw == self.raw)
            .ok_or_else(cleanup_changed)?;
        let key = self.key.clone();
        let input = self.input.clone();
        let token = cancel.clone();
        let current =
            tokio::task::spawn_blocking(move || Self::inspect_entry(key, raw, input, &token))
                .await
                .map_err(|e| EngineError::Io(e.to_string()))?;
        match current {
            Ok(Some(record)) if record == self => {
                self.describe(&mut summary.recovery);
                Ok(Some(blocked.conflict(&self.input, &self.staged)))
            }
            Ok(_) | Err(EngineError::UnsafePath(_)) => Err(cleanup_changed()),
            Err(error) => Err(error),
        }
    }

    async fn apply(
        mut self,
        engine: &EngineHandle,
        summary: &mut UploadSummary,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let storage = engine.storage();
        let (source, mut journal) = Journal::parse(&self.key, &self.raw)?;
        let current = if matches!(self.action, Some(Recovery::PreviouslyRestored { .. })) {
            self.input.canonicalize().ok()
        } else {
            missing_source(&self.input)
        };
        if current.as_ref() != Some(&source) || recovery_parent(&source, self.parent)?.is_none() {
            return Err(cleanup_changed());
        }
        if let Some(action) = self.action {
            if let Recovery::Restore(identity) = action {
                journal.source_parent = self.parent;
                journal.restoring = Some(identity);
                journal.protect_quarantine();
            }
            // Recheck the row before retiring a link as well as before a rename.
            let intent = journal.encode()?;
            if !storage
                .replace_app_metadata_if(&self.key, &self.raw, &intent, tdl_core::now_unix_ms())
                .await?
            {
                return Err(cleanup_changed());
            }
            self.raw = intent;
            let outcome = journal
                .restore_recorded(engine, source, self.staged.clone(), Some(action), cancel)
                .await
                .and_then(|result| {
                    result.record_restore(&self.input, &self.staged, &mut summary.recovery)
                });
            // An observed conflict invalidates the approval even if the
            // original directory is back by the time we handle the error.
            match outcome {
                Err(EngineError::UnsafePath(_)) => return Err(cleanup_changed()),
                Err(EngineError::Io(_))
                    if recovery_parent(&self.staged, self.parent)?.is_none() =>
                {
                    return Err(cleanup_changed());
                }
                other => other?,
            }
        } else if !stage_missing(&self.staged)? {
            // A later entry may have changed while we restored an earlier one.
            return Err(cleanup_changed());
        } else {
            self.describe(&mut summary.recovery);
        }
        if !storage.delete_app_metadata_if(&self.key, &self.raw).await? {
            return Err(cleanup_changed());
        }
        Ok(())
    }
}
