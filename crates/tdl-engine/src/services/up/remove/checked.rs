//! Resume an interrupted, confirmed removal without scanning a new upload batch.

use super::legacy::LegacyCleanup;
use super::{
    JOURNAL_PREFIX, Journal, Recovery, RemovalOutcome, StagedEntry, acquire_lock, changed_parent,
    entry_metadata, private_entry, recovery_action, recovery_parent, restore_into, verified_parent,
};
use crate::services::file_identity::{FileIdentity, metadata};
use crate::services::plan::fingerprint;
use crate::services::up::{BatchMode, UploadOptions, UploadPreview, UploadRecovery, UploadSummary};
use crate::{CancelToken, EngineError, EngineHandle};
use std::path::{Path, PathBuf};
use tdl_storage::{decode_path, encode_path};

pub(super) fn can_restore(meta: &cap_std::fs::Metadata) -> bool {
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

#[cfg(windows)]
fn mount_id(path: &Path) -> Result<u64, EngineError> {
    use std::os::windows::fs::OpenOptionsExt as _;

    // A volume can be mounted below a directory on the same drive.
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(winx::file::Flags::FILE_FLAG_BACKUP_SEMANTICS.bits())
        .open(path)?;
    Ok(winx::winapi_util::file::information(&file)?.volume_serial_number())
}

#[cfg(any(unix, windows))]
pub(super) fn same_mount(source: &Path, root: &Path) -> Result<bool, EngineError> {
    #[cfg(windows)]
    if std::fs::canonicalize(source)?.components().next() != root.components().next() {
        return Ok(false);
    }
    Ok(mount_id(source)? == mount_id(root)?)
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
    stage: &StagedEntry<'_>,
    meta: &cap_std::fs::Metadata,
    identity: &FileIdentity,
    cancel: &CancelToken,
) -> Result<RemovalOutcome, EngineError> {
    if !can_restore(meta) {
        return Err(changed_quarantine(stage.path));
    }
    let staged = stage.inspect(meta, Some(cancel))?;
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
                // The parent can change while the restore intent is saved.
                let outcome = match recovery_parent(&source, parent)? {
                    Some(dir) => restore_into(&dir, &private_entry(&quarantine)?, &source)?,
                    None => RemovalOutcome::BlockedParent,
                };
                return Ok(Some((quarantine, source, outcome)));
            }
            private_entry(&quarantine)?.remove().map(|()| None)
        })
        .await
        .map_err(|e| EngineError::Io(e.to_string()))??;
        let Some((staged, source, outcome)) = moved else {
            return Ok(RemovalOutcome::Removed);
        };
        if outcome.blocked_restore().is_some() {
            return Ok(outcome);
        }
        outcome.record_restore(&source, &staged, recovery)?;
        Err(removal_changed(&source))
    }

    fn checked_action(
        &self,
        source: &Path,
        stage: &StagedEntry<'_>,
        cancel: &CancelToken,
    ) -> Result<(Recovery, Option<cap_std::fs::Dir>), EngineError> {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        if self.verified && stage.metadata()?.is_none() {
            return Ok((Recovery::PreviouslyRemoved, None));
        }
        if let Some(identity) = self.restoring {
            if self.verified {
                return Err(changed_quarantine(stage.path));
            }
            return self.inspect_restore(source, cancel, |_| {
                restored_source(identity, source, stage, cancel)
            });
        }
        let action = recovery_action(source, stage, &self.identity, true, cancel)?;
        if self.verified && action != Recovery::Quarantined {
            return Err(changed_quarantine(stage.path));
        }
        let parent = match action {
            Recovery::Restore(_) => match recovery_parent(source, self.source_parent)? {
                Some(dir) => Some(dir),
                None => return Ok((Recovery::BlockedParent, None)),
            },
            Recovery::Source { matched: true, .. } => {
                verified_parent(source, self.source_parent)?;
                None
            }
            _ => None,
        };
        Ok((action, parent))
    }
}

// A successful rename leaves only the source. The no-replace fallback can
// also leave both names if interrupted between hard_link and remove_file.
pub(super) fn restored_source(
    identity: FileIdentity,
    source: &Path,
    stage: &StagedEntry<'_>,
    cancel: &CancelToken,
) -> Result<Recovery, EngineError> {
    let staged = stage.metadata()?;
    let unverified = || {
        EngineError::UnsafePath(format!(
            "cannot verify restoration of '{}', manual recovery required",
            source.display()
        ))
    };
    let Some(meta) = entry_metadata(source)? else {
        // The journal identifies the replacement even if the move never started.
        let meta = staged.ok_or_else(unverified)?;
        let action = Recovery::replacement(source, stage, &meta, Some(cancel))?;
        if action != Recovery::Restore(identity) {
            return Err(changed_quarantine(stage.path));
        }
        return Ok(action);
    };
    // Neither a rename nor a no-follow link changes the entry's inode.
    // Never open a special file to verify either name.
    let restored = if meta.is_file() {
        // Fingerprinting verifies the open file. Its name can change during the read.
        identity.matches(source, &meta, Some(cancel))?
            && entry_metadata(source)?.is_some_and(|now| identity.same_file(source, &now))
    } else {
        cfg!(unix) && identity == FileIdentity::from_path(source, &meta)
    };
    if !restored {
        if staged.is_some() {
            return Ok(Recovery::BlockedRestore);
        }
        return Err(unverified());
    }
    if let Some(m) = &staged
        && stage.identity(m)? != metadata(identity)
    {
        return Err(changed_quarantine(stage.path));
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

pub(super) fn cleanup_changed() -> EngineError {
    EngineError::execution_change(serde_json::json!({"field":"cleanup_id"}))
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
        let (action, restore_dir) =
            journal.checked_action(&source, &private_entry(&quarantine)?, cancel)?;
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
            Recovery::BlockedRestore | Recovery::BlockedParent => {
                Some(&mut summary.blocked_restorations)
            }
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

    fn finish(mut self, cancel: &CancelToken) -> Result<(Self, RemovalOutcome), EngineError> {
        let stage = private_entry(&self.quarantine)?;
        let recheck = || {
            self.journal
                .checked_action(&self.source, &stage, cancel)
                .map(|(action, _)| action)
        };
        let current = recheck()?;
        if current.blocked() && (!self.action.blocked() || current == self.action) {
            self.action = current;
            return Ok((self, RemovalOutcome::BlockedRestore));
        }
        if current != self.action {
            if self.action.blocked() {
                return Err(self.conflict_changed());
            }
            return Err(removal_changed(&self.source));
        }
        if let Some(parent) = &self.restore_dir {
            let outcome = match restore_into(parent, &stage, &self.source) {
                // Some filesystems report a different error for an occupied name.
                Err(_) if recheck()?.blocked() => RemovalOutcome::BlockedRestore,
                other => other?,
            };
            return Ok((self, outcome));
        }
        let removed = self.removal();
        let result = current.apply(
            &self.source,
            &stage,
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
        if let Some(blocked) = result.blocked_restore()
            && !done.action.blocked()
        {
            done.action = blocked;
        }
        Ok(done)
    }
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
    let (mut view, pending) = if entries.is_empty() {
        (UploadPreview::default(), Vec::new())
    } else {
        let token = cancel.clone();
        let data_dir = engine.config().app.data_dir.clone();
        tokio::task::spawn_blocking(move || inspect_cleanup(entries, &data_dir, &token))
            .await
            .map_err(|e| EngineError::Io(e.to_string()))??
    };
    // A checked journal owns both names. Independent legacy entries can
    // still be reviewed and finished while a checked restore is blocked.
    let reserved = pending
        .iter()
        .flat_map(|e| [e.source.as_path(), e.quarantine.as_path()])
        .collect();
    let legacy = LegacyCleanup::inspect(engine, opts, mode, &reserved, cancel).await?;
    // Preserve the original error for a preview with no independent work.
    if mode == BatchMode::Snapshot
        && legacy.is_empty()
        && view.summary.would_remove_files.is_empty()
        && view.summary.recovery.restorations.is_empty()
        && let Some(entry) = pending.iter().find(|e| e.action == Recovery::BlockedParent)
    {
        return Err(changed_parent(&entry.source));
    }
    let mut ids = Vec::new();
    if !pending.is_empty() {
        ids.push(fingerprint((
            &id,
            pending.iter().map(|e| &e.action).collect::<Vec<_>>(),
        )));
    }
    for record in &legacy {
        record.describe(&mut view.summary.recovery);
        ids.push(record.cleanup_id(prefix));
    }
    // Preserve existing approval IDs when there is only one kind of work.
    let cleanup_id = match ids.len() {
        0 => return Ok(None),
        1 => ids.pop(),
        _ => Some(fingerprint(ids)),
    };
    let plan = view.snapshot(
        engine,
        opts.caption.as_deref().unwrap_or(""),
        true,
        opts.restart,
        &[],
        cleanup_id,
    );
    if mode == BatchMode::Snapshot {
        view.summary.plan = Some(plan);
        return Ok(Some(view.summary));
    }
    let expected = opts.expected_plan.as_ref().expect("checked cleanup");
    let (receipt, _locks) = expected.begin(plan, engine, cancel).await?;
    let mut summary = UploadSummary {
        receipt: Some(receipt),
        ..Default::default()
    };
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
    let _lock = acquire_lock(engine, cancel).await?;
    if fingerprint(engine.storage().list_app_metadata_prefix(prefix).await?) != id
        || LegacyCleanup::inspect(engine, opts, mode, &reserved, cancel).await? != legacy
    {
        return Err(cleanup_changed());
    }
    let result = finish(engine, pending, legacy, &mut summary, cancel).await;
    summary.finish(result).map(Some)
}

async fn finish(
    engine: &EngineHandle,
    pending: Vec<Entry>,
    legacy: Vec<LegacyCleanup>,
    summary: &mut UploadSummary,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    // Leave blocked entries in the journal and finish independent work.
    let mut result = Ok(());
    for entry in pending {
        let blocked = entry.action.blocked();
        let done = match entry.commit(engine, &mut summary.recovery, cancel).await {
            Err(error @ EngineError::PlanChanged { .. }) if blocked => {
                result = Err(error);
                continue;
            }
            other => other?,
        };
        let path = done.record(&mut summary.recovery);
        if done.action.blocked() {
            if !blocked {
                result = Err(done.conflict_changed());
            } else if result.is_ok() {
                result = Err(done.action.conflict(&done.source, &done.quarantine));
            }
            continue;
        }
        summary.removed_files.extend(path);
        engine.storage().delete_app_metadata(&done.key).await?;
    }
    for record in legacy {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        match record.finish(engine, summary, cancel).await {
            Ok(Some(error)) if result.is_ok() => result = Err(error),
            Ok(_) => {}
            Err(error @ EngineError::PlanChanged { .. }) => result = Err(error),
            Err(error) => return Err(error),
        }
    }
    result
}

#[cfg(windows)]
#[test]
fn windows_mount_check_accepts_files_and_directories_on_the_same_volume() {
    let temp = tempfile::tempdir().expect("directory");
    let root = std::fs::canonicalize(temp.path()).expect("canonical root");
    let source = root.join("upload");
    let file = std::fs::File::create(&source).expect("file");
    let info = winx::winapi_util::file::information(&file).expect("volume");
    assert_eq!(
        mount_id(&root).expect("directory"),
        info.volume_serial_number()
    );
    assert!(same_mount(&source, &root).expect("compare"));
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
        restored_source(id, &source, &entry, &CancelToken::new()),
        Ok(Recovery::PreviouslyRestored { linked: true })
    );
}
