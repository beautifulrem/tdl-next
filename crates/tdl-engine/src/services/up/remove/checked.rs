//! Resume an interrupted, confirmed removal without scanning a new upload batch.

use super::{
    JOURNAL_PREFIX, Journal, Recovery, RemovalOutcome, acquire_lock, entry_metadata,
    occupied_source, private_entry, recovery_action, restore_into, verified_parent,
};
use crate::services::file_identity::{FileIdentity, OsIdentity};
use crate::services::plan::fingerprint;
use crate::services::up::{BatchMode, UploadOptions, UploadPreview, UploadRecovery, UploadSummary};
use crate::{CancelToken, EngineError, EngineHandle};
use std::path::{Path, PathBuf};
use tdl_storage::{decode_path, encode_path};

pub(super) fn can_restore(meta: &std::fs::Metadata) -> bool {
    cfg!(any(target_os = "linux", target_os = "macos"))
        || meta.is_file()
        || (cfg!(unix) && !meta.is_dir())
}

pub(super) fn private_dir(dir: &Path) -> Result<PathBuf, EngineError> {
    tdl_storage::reject_symlink_entry(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if dir.metadata()?.mode() & 0o077 != 0 {
            return Err(EngineError::UnsafePath(
                "checked --rm requires a private data directory".into(),
            ));
        }
    }
    Ok(std::fs::canonicalize(dir)?)
}

// Linux refuses renames across bind mounts even when st_dev is identical.
#[cfg(target_os = "linux")]
fn mount_id(path: &Path) -> Result<u64, EngineError> {
    use rustix::fs::{AtFlags, CWD, StatxFlags, statx};

    let mask = StatxFlags::MNT_ID;
    let info = statx(CWD, path, AtFlags::SYMLINK_NOFOLLOW, mask)
        .map_err(|e| EngineError::from_io_with_path(path.display().to_string(), e.into()))?;
    if info.stx_mask & mask.bits() == 0 {
        return Err(EngineError::UnsafePath(format!(
            "cannot verify the mount for '{}'. Preview again without --rm",
            path.display()
        )));
    }
    Ok(info.stx_mnt_id)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn mount_id(path: &Path) -> Result<u64, EngineError> {
    use std::os::unix::fs::MetadataExt as _;
    Ok(std::fs::symlink_metadata(path)?.dev())
}

#[cfg(unix)]
pub(super) fn same_mount(source: &Path, root: &Path) -> Result<bool, EngineError> {
    Ok(mount_id(source)? == mount_id(root)?)
}

#[cfg(windows)]
pub(super) fn same_mount(source: &Path, root: &Path) -> Result<bool, EngineError> {
    Ok(std::fs::canonicalize(source)?.components().next() == root.components().next())
}

/// Check every planned move before sending the first batch. The rename itself
/// remains authoritative if a mount changes or a filesystem refuses the move.
#[cfg(any(unix, windows))]
pub(in crate::services::up) async fn check_volume(
    engine: &EngineHandle,
    paths: Vec<PathBuf>,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    if paths.is_empty() {
        return Ok(());
    }
    let dir = engine.config().app.data_dir.clone();
    let cancel = cancel.clone();
    tokio::task::spawn_blocking(move || {
        let root = private_dir(&dir)?;
        for path in paths {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            if !same_mount(&path, &root)? {
                return Err(EngineError::UnsafePath(format!(
                    "checked --rm requires '{}' and the private data directory on the same filesystem mount. Preview again without --rm",
                    path.display()
                )));
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| EngineError::Io(e.to_string()))?
}

/// Keep pending identities discoverable across versions. Only a checked retry
/// for this account and invocation may finish their cleanup.
pub(in crate::services::up) fn prefix(
    engine: &EngineHandle,
    opts: &UploadOptions,
) -> Result<String, EngineError> {
    let paths = opts
        .paths
        .iter()
        .map(|p| std::path::absolute(p).map(|p| encode_path(&p)))
        .collect::<Result<Vec<_>, _>>()?;
    let scope = fingerprint((
        engine.session_owner(),
        &opts.namespace,
        paths,
        &opts.chat,
        opts.topic_id,
        &opts.caption,
        &opts.include_exts,
        &opts.exclude_exts,
        opts.photo,
        opts.group,
        opts.restart,
    ));
    Ok(format!("{JOURNAL_PREFIX}checked:{scope}:"))
}

// A failed or interrupted read cannot authorize either unlink or rollback.
// Keep the private name and its journal for the next checked preview.
pub(super) fn inspect_staged(
    path: &Path,
    meta: &std::fs::Metadata,
    identity: &FileIdentity,
    cancel: &CancelToken,
) -> Result<RemovalOutcome, EngineError> {
    if !can_restore(meta) {
        return Err(changed_quarantine(path));
    }
    let mut staged = FileIdentity::from_path(path, meta);
    if meta.is_file() {
        staged.fingerprint(path, Some(cancel), None)?;
    }
    // Persist even a non-file replacement before returning it. Without a
    // marker the next preview cannot distinguish a rollback from a lost file.
    Ok(RemovalOutcome::Staged {
        restore: (!meta.is_file() || staged != *identity).then_some(staged),
    })
}

impl Journal {
    // Persist the identity before either operation on the private name.
    // A retry must distinguish a successful rollback from a missing source.
    pub(super) async fn finish_staged(
        &mut self,
        engine: &EngineHandle,
        key: &str,
        quarantine: PathBuf,
        restore: Option<FileIdentity>,
        recovery: &mut UploadRecovery,
    ) -> Result<RemovalOutcome, EngineError> {
        if !self.verified {
            self.verified = restore.is_none();
            self.restoring = restore;
            self.save(engine, key).await?;
        }
        let source = restore.map(|_| decode_path(&self.source)).transpose()?;
        let parent = self.source_parent;
        let moved = tokio::task::spawn_blocking(move || {
            if let Some(source) = source {
                let dir = verified_parent(&source, parent)?;
                let outcome = restore_into(&dir, &quarantine, &source)?;
                return Ok(Some((quarantine, source, outcome)));
            }
            private_entry(&quarantine)?.remove().map(|()| None)
        })
        .await
        .map_err(|e| EngineError::Io(e.to_string()))??;
        let Some((staged, source, outcome)) = moved else {
            return Ok(RemovalOutcome::Removed);
        };
        if outcome == RemovalOutcome::BlockedRestore {
            return Ok(outcome);
        }
        // Keep the journal for acknowledgement, but report this run's rollback
        // even when the original upload was an idempotent skip.
        recovery
            .restorations
            .insert(staged.display().to_string(), source.display().to_string());
        if let RemovalOutcome::RestoredWithAlias(error) = outcome {
            return Err(error);
        }
        Err(removal_changed(&source))
    }

    fn checked_action(
        &self,
        source: &Path,
        quarantine: &Path,
        cancel: &CancelToken,
    ) -> Result<Recovery, EngineError> {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        if self.verified && entry_metadata(quarantine)?.is_none() {
            return Ok(Recovery::PreviouslyRemoved);
        }
        let action = match self.restoring {
            Some(identity) => restored_source(identity, source, quarantine, cancel)?,
            None => recovery_action(source, quarantine, &self.identity, Some(cancel))?,
        };
        if self.verified && action != Recovery::Quarantined {
            return Err(changed_quarantine(quarantine));
        }
        if matches!(
            action,
            Recovery::Source { matched: true, .. } | Recovery::PreviouslyRestored { .. }
        ) {
            verified_parent(source, self.source_parent)?;
        }
        Ok(action)
    }
}

// A successful rename leaves only the source. The no-replace fallback can
// also leave both names if interrupted between hard_link and remove_file.
fn restored_source(
    identity: FileIdentity,
    source: &Path,
    quarantine: &Path,
    cancel: &CancelToken,
) -> Result<Recovery, EngineError> {
    let staged = entry_metadata(quarantine)?;
    let unverified = || {
        EngineError::UnsafePath(format!(
            "cannot verify restoration of '{}', manual recovery required",
            source.display()
        ))
    };
    let Some(meta) = entry_metadata(source)? else {
        // The journal identifies the replacement even if the move never started.
        let meta = staged.ok_or_else(unverified)?;
        let action = Recovery::replacement(source, quarantine, &meta, Some(cancel))?;
        if action != Recovery::Restore(identity) {
            return Err(changed_quarantine(quarantine));
        }
        return Ok(action);
    };
    // Neither a rename nor a no-follow link changes the entry's inode.
    // Never open a special file to verify either name.
    let special = |path: &Path, meta: &std::fs::Metadata| {
        cfg!(unix) && !meta.is_file() && identity == FileIdentity::from_path(path, meta)
    };
    let restored = if meta.is_file() {
        identity.matches(source, &meta, Some(cancel))?
    } else {
        special(source, &meta)
    };
    if !restored {
        if staged.is_some() {
            return Ok(Recovery::BlockedRestore);
        }
        return Err(unverified());
    }
    if staged
        .as_ref()
        .is_some_and(|m| !identity.same_file(quarantine, m) && !special(quarantine, m))
    {
        return Err(changed_quarantine(quarantine));
    }
    Ok(Recovery::PreviouslyRestored {
        linked: staged.is_some(),
    })
}

pub(super) fn changed_quarantine(path: &Path) -> EngineError {
    EngineError::UnsafePath(format!(
        "changed upload quarantine '{}', manual recovery required",
        path.display()
    ))
}

pub(super) fn removal_changed(source: &Path) -> EngineError {
    EngineError::execution_change(serde_json::json!({
        "field": "would_remove_files", "source_path": source.display().to_string()
    }))
}

struct Entry {
    key: String,
    source: PathBuf,
    quarantine: PathBuf,
    journal: Journal,
    action: Recovery,
    restore_dir: Option<cap_std::fs::Dir>,
}

impl Entry {
    fn inspect(
        (key, raw): (String, String),
        data_dir: &Path,
        cancel: &CancelToken,
    ) -> Result<Self, EngineError> {
        let (source, journal) = Journal::parse(&key, &raw)?;
        let quarantine = journal.checked_quarantine(&key, data_dir)?;
        let action = journal.checked_action(&source, &quarantine, cancel)?;
        let restore_dir = matches!(action, Recovery::Restore(_))
            .then(|| verified_parent(&source, journal.source_parent))
            .transpose()?;
        Ok(Self {
            key,
            source,
            quarantine,
            journal,
            action,
            restore_dir,
        })
    }

    fn removal(&self) -> Option<&Path> {
        match self.action {
            Recovery::Quarantined => Some(&self.quarantine),
            Recovery::Source { matched: true, .. } => Some(&self.source),
            _ => None,
        }
    }

    fn record(&self, summary: &mut UploadRecovery) -> Option<PathBuf> {
        let restore = match self.action {
            Recovery::Restore(_) => Some(&mut summary.restorations),
            Recovery::BlockedRestore => Some(&mut summary.blocked_restorations),
            _ => None,
        };
        if let Some(paths) = restore {
            paths.insert(
                self.quarantine.display().to_string(),
                self.source.display().to_string(),
            );
            return None;
        }
        let original = self
            .journal
            .display_path
            .clone()
            .unwrap_or_else(|| self.source.display().to_string());
        let Some(path) = self.removal() else {
            match self.action {
                Recovery::PreviouslyRemoved => summary.previously_removed_files.push(original),
                Recovery::PreviouslyRestored { .. } => summary
                    .previously_restored_files
                    .push(self.source.display().to_string()),
                _ => summary.unconfirmed_removals.push(original),
            }
            return None;
        };
        let name = path.display().to_string();
        if name != original {
            summary.cleanup_sources.insert(name, original);
        }
        Some(path.to_owned())
    }

    fn finish(self, cancel: &CancelToken) -> Result<(Self, RemovalOutcome), EngineError> {
        let recheck = || {
            self.journal
                .checked_action(&self.source, &self.quarantine, cancel)
        };
        let current = recheck()?;
        if current == Recovery::BlockedRestore
            && matches!(self.action, Recovery::Restore(_) | Recovery::BlockedRestore)
        {
            return Ok((self, RemovalOutcome::BlockedRestore));
        }
        if current != self.action {
            if self.action == Recovery::BlockedRestore {
                return Err(self.conflict_changed());
            }
            return Err(removal_changed(&self.source));
        }
        if let Some(parent) = &self.restore_dir {
            let outcome = match restore_into(parent, &self.quarantine, &self.source) {
                // Some filesystems report a different error for an occupied name.
                Err(_) if recheck()? == Recovery::BlockedRestore => RemovalOutcome::BlockedRestore,
                other => other?,
            };
            return Ok((self, outcome));
        }
        let removed = self.removal();
        let result = current.apply(
            &self.source,
            &private_entry(&self.quarantine)?,
            &self.journal.identity,
            self.journal.source_parent,
            Some(cancel),
        )?;
        if matches!(result, RemovalOutcome::Staged { .. }) != removed.is_some() {
            return Err(removal_changed(&self.source));
        }
        Ok((self, result))
    }

    fn conflict_changed(&self) -> EngineError {
        EngineError::execution_change(serde_json::json!({
            "field": "blocked_restorations", "source_path": self.source.display().to_string()
        }))
    }

    async fn commit(
        mut self,
        engine: &EngineHandle,
        recovery: &mut UploadRecovery,
        cancel: &CancelToken,
    ) -> Result<Self, EngineError> {
        if let Recovery::Restore(identity) = self.action {
            self.journal.restoring = Some(identity);
            self.journal.save(engine, &self.key).await?;
        }
        let token = cancel.clone();
        let (mut done, mut result) = tokio::task::spawn_blocking(move || self.finish(&token))
            .await
            .map_err(|e| EngineError::Io(e.to_string()))??;
        if let RemovalOutcome::Staged { restore } = result {
            result = done
                .journal
                .finish_staged(
                    engine,
                    &done.key,
                    done.quarantine.clone(),
                    restore,
                    recovery,
                )
                .await?;
        }
        if let RemovalOutcome::RestoredWithAlias(error) = result {
            done.record(recovery);
            return Err(error);
        }
        if result == RemovalOutcome::BlockedRestore {
            done.action = Recovery::BlockedRestore;
        }
        Ok(done)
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

// Old ordinary journals did not identify the source directory. Absence alone
// cannot distinguish a completed unlink from a moved directory. Only offer
// acknowledgement for a single explicitly named, still missing input.
async fn missing_legacy(
    engine: &EngineHandle,
    paths: &[PathBuf],
    mode: BatchMode,
) -> Result<Option<(String, String, OsIdentity)>, EngineError> {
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
            Some((key, raw, staged))
        })
        .await?;
    let Some((key, raw, staged)) = records.into_iter().next() else {
        return Ok(None);
    };
    let dir = super::restore_parent(&source)?;
    for path in [&source, &staged, &staged.with_extension("stage")] {
        let meta = dir.symlink_metadata(path.file_name().expect("file name"));
        if meta.is_ok() && path != &source && mode == BatchMode::Snapshot {
            return Err(EngineError::UnsafePath(super::unresolved_removal(
                &source, path,
            )));
        }
        if !matches!(meta, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
            return Ok(None);
        }
    }
    Ok(Some((key, raw, OsIdentity::directory(&dir)?)))
}

fn inspect_cleanup(
    entries: Vec<(String, String)>,
    data_dir: &Path,
    cancel: &CancelToken,
) -> Result<(UploadPreview, Vec<Entry>), EngineError> {
    let mut view = UploadPreview::default();
    let mut pending = Vec::with_capacity(entries.len());
    for row in entries {
        let entry = Entry::inspect(row, data_dir, cancel)?;
        let path = entry.record(&mut view.summary.recovery);
        view.summary.would_remove_files.extend(path);
        pending.push(entry);
    }
    Ok((view, pending))
}

pub(in crate::services::up) async fn resume(
    engine: &EngineHandle,
    opts: &UploadOptions,
    mode: BatchMode,
    prefix: &str,
    cancel: &CancelToken,
) -> Result<Option<UploadSummary>, EngineError> {
    let entries = engine.storage().list_app_metadata_prefix(prefix).await?;
    let id = fingerprint(&entries);
    let (mut view, pending, legacy) = if entries.is_empty() {
        let Some(record) = missing_legacy(engine, &opts.paths, mode).await? else {
            return Ok(None);
        };
        let mut view = UploadPreview::default();
        view.summary
            .recovery
            .unconfirmed_removals
            .push(opts.paths[0].display().to_string());
        (view, Vec::new(), Some(record))
    } else {
        let token = cancel.clone();
        let data_dir = engine.config().app.data_dir.clone();
        let (view, pending) =
            tokio::task::spawn_blocking(move || inspect_cleanup(entries, &data_dir, &token))
                .await
                .map_err(|e| EngineError::Io(e.to_string()))??;
        (view, pending, None)
    };
    // A staged replacement can differ from the delivered source. Bind the
    // inspected actions or the exact legacy record and its current directory.
    let cleanup_id = match &legacy {
        Some(record) => fingerprint((prefix, record)),
        None => fingerprint((&id, pending.iter().map(|e| &e.action).collect::<Vec<_>>())),
    };
    let plan = view.snapshot(
        engine,
        opts.caption.as_deref().unwrap_or(""),
        true,
        opts.restart,
        &[],
        Some(cleanup_id),
    );
    if mode == BatchMode::Snapshot {
        view.summary.plan = Some(plan);
        return Ok(Some(view.summary));
    }
    let expected = opts.expected_plan.as_ref().expect("checked cleanup");
    let (receipt, _locks) = expected.begin(plan, engine, cancel).await?;
    if let Some(record) = legacy {
        let _lock = acquire_lock(engine, cancel).await?;
        let (key, raw, _) = &record;
        if missing_legacy(engine, &opts.paths, mode).await?.as_ref() != Some(&record)
            || !engine.storage().delete_app_metadata_if(key, raw).await?
        {
            return Err(EngineError::execution_change(
                serde_json::json!({"field":"cleanup_id"}),
            ));
        }
        view.summary.receipt = Some(receipt);
        return Ok(Some(view.summary));
    }
    #[cfg(any(unix, windows))]
    {
        let mut paths = view.summary.would_remove_files;
        paths.extend(
            pending
                .iter()
                .filter(|e| matches!(e.action, Recovery::Restore(_)))
                .filter_map(|e| e.source.parent().map(Path::to_owned)),
        );
        check_volume(engine, paths, cancel).await?;
    }
    let mut summary = UploadSummary {
        receipt: Some(receipt),
        ..Default::default()
    };
    let result = finish(engine, prefix, id, pending, &mut summary, cancel).await;
    summary.finish(result).map(Some)
}

async fn finish(
    engine: &EngineHandle,
    prefix: &str,
    id: String,
    pending: Vec<Entry>,
    summary: &mut UploadSummary,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    let _lock = acquire_lock(engine, cancel).await?;
    if fingerprint(engine.storage().list_app_metadata_prefix(prefix).await?) != id {
        return Err(EngineError::execution_change(
            serde_json::json!({"field":"cleanup_id"}),
        ));
    }
    // Leave blocked entries in the journal and finish independent work.
    let mut result = Ok(());
    for entry in pending {
        let blocked = entry.action == Recovery::BlockedRestore;
        let done = match entry.commit(engine, &mut summary.recovery, cancel).await {
            Err(error @ EngineError::PlanChanged { .. }) if blocked => {
                result = Err(error);
                continue;
            }
            other => other?,
        };
        let path = done.record(&mut summary.recovery);
        if done.action == Recovery::BlockedRestore {
            if !blocked {
                result = Err(done.conflict_changed());
            } else if result.is_ok() {
                result = Err(occupied_source(&done.source, &done.quarantine));
            }
            continue;
        }
        summary.removed_files.extend(path);
        engine.storage().delete_app_metadata(&done.key).await?;
    }
    result
}

#[cfg(unix)]
#[test]
fn interrupted_link_restore_checks_the_symlink_itself() {
    let root = tempfile::tempdir().expect("directory");
    let staged = root.path().join("staged");
    let source = root.path().join("source");
    std::os::unix::fs::symlink("missing", &staged).expect("dangling link");
    let id = FileIdentity::from_path(&staged, &staged.symlink_metadata().expect("link metadata"));
    let entry = private_entry(&staged).expect("parent");
    entry
        .dir
        .hard_link(entry.name(), &entry.dir, "source")
        .expect("link without following");
    assert_eq!(
        restored_source(id, &source, &staged, &CancelToken::new()),
        Ok(Recovery::PreviouslyRestored { linked: true })
    );
}
