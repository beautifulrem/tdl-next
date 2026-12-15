use super::{ActiveDownloadPathsGuard, EngineHandle};
use crate::EngineError;
use crate::disk::{DestCollisionKey, StagingPaths, dest_collision_key, is_private_staging};
use std::path::Path;
use tdl_core::{TransferId, TransferKind, TransferTask};

impl EngineHandle {
    pub(super) async fn reserve_existing_partial(
        &self,
        id: TransferId,
        paths: &mut StagingPaths,
    ) -> Result<
        (
            crate::transfer_lock::ItemLock,
            Option<ActiveDownloadPathsGuard>,
        ),
        EngineError,
    > {
        let part = paths.part_path.as_path().to_owned();
        let lock = tokio::task::spawn_blocking(move || {
            crate::disk::try_acquire_destination_lock(&part)?.ok_or_else(|| {
                EngineError::InvalidInput(format!(
                    "staging path '{}' is already in use",
                    part.display()
                ))
            })
        })
        .await
        .map_err(|e| EngineError::Io(e.to_string()))??;
        let part = paths.part_path.as_path();
        if !self.is_another_output(id, part).await?
            && (is_private_staging(id, part) || self.can_use_legacy_partial(id, part).await?)
        {
            return Ok((lock, None));
        }

        // Leave a shared or replaced partial alone and use the private name.
        let base = paths.final_path.base_dir().to_owned();
        let relative = paths.final_path.relative_path().to_owned();
        let fresh = tokio::task::spawn_blocking(move || {
            let fresh = crate::disk::resolve_download_paths(&base, &relative, id, false)?;
            if fresh.part_path.as_path().try_exists()? {
                return Err(EngineError::UnsafePath(
                    "staging path is another download's destination".into(),
                ));
            }
            Ok(fresh)
        })
        .await
        .map_err(|e| EngineError::Io(e.to_string()))??;
        let guard = self.try_reserve_download_path(fresh.part_path.as_path())?;
        *paths = fresh;
        Ok((lock, Some(guard)))
    }

    async fn can_use_legacy_partial(
        &self,
        id: TransferId,
        path: &Path,
    ) -> Result<bool, EngineError> {
        let key = dest_collision_key(path);
        if self
            .storage()
            .list_unfinished_tasks(None)
            .await?
            .iter()
            .any(|other| {
                other.id != id
                    && other
                        .staging_path
                        .as_deref()
                        .is_some_and(|p| dest_collision_key(p) == key)
            })
        {
            return Ok(false);
        }
        self.inner.kernel.legacy_partial_matches(id, path).await
    }

    async fn is_another_output(&self, id: TransferId, path: &Path) -> Result<bool, EngineError> {
        let key = dest_collision_key(path);
        Ok(self
            .storage()
            .other_part_destinations(id)
            .await?
            .iter()
            .any(|dest| dest_collision_key(dest) == key))
    }

    /// Deletes a canceled download's `.part`: a terminal task can never resume it, and startup
    /// reconciliation skips terminal tasks, so the (possibly preallocated) file would stay forever.
    /// Kept when another unfinished task or active in-process download stages into it.
    pub(super) async fn discard_staging(
        &self,
        task: &TransferTask,
        held_keys: &[DestCollisionKey],
    ) {
        if task.kind != TransferKind::Download {
            return;
        }
        let Some(part) = task.staging_path.as_deref() else {
            return;
        };
        let part_key = dest_collision_key(part);
        // Reserve `part_key` across `list_tasks` and `remove_file` unless the caller already holds
        // it, so a concurrent `run_download` cannot open this `.part` file and lose it mid-write.
        let _reservation = if held_keys.contains(&part_key) {
            None
        } else {
            let Some(guard) = self.try_reserve_staging_path(part_key.clone()) else {
                return;
            };
            Some(guard)
        };
        // A previously paused transfer can have lost its partial file to a
        // later download with that exact final name. Check under its path lock.
        let path = part.to_path_buf();
        let Ok(Some((safe, lock))) = tokio::task::spawn_blocking(move || {
            let parent = path.parent()?;
            let safe =
                tdl_core::SafePath::resolve_contained(parent, Path::new(path.file_name()?)).ok()?;
            if !staging_parent_matches(parent, safe.base_dir()) {
                return None;
            }
            let lock = crate::disk::try_acquire_destination_lock(safe.as_path()).ok()??;
            Some((safe, lock))
        })
        .await
        else {
            return;
        };
        if self
            .is_another_output(task.id, safe.as_path())
            .await
            .unwrap_or(true)
        {
            return;
        }
        if !is_private_staging(task.id, part) {
            let legacy = task.destination.as_deref().is_some_and(|dest| {
                part.extension().is_some_and(|ext| ext == "part")
                    && part.file_stem() == dest.file_name()
                    && dest
                        .parent()
                        .is_some_and(|parent| staging_parent_matches(parent, safe.base_dir()))
            });
            if !legacy
                || !self
                    .inner
                    .kernel
                    .legacy_partial_matches(task.id, safe.as_path())
                    .await
                    .unwrap_or(false)
            {
                return;
            }
        }
        let shared = self
            .inner
            .storage
            .list_unfinished_tasks(None)
            .await
            .map_or(true, |tasks| {
                tasks.iter().any(|t| {
                    t.staging_path
                        .as_deref()
                        .is_some_and(|p| dest_collision_key(p) == part_key)
                })
            });
        if !shared {
            let _ = tokio::task::spawn_blocking(move || {
                let _guard = lock;
                safe.remove_existing_file_checked()
            })
            .await;
        }
    }
}

/// New tasks store canonical paths. Legacy paths may use the system temp directory's
/// spelling, but must never follow a redirected download subdirectory.
fn staging_parent_matches(recorded: &Path, resolved: &Path) -> bool {
    if recorded == resolved {
        return true;
    }
    #[cfg(target_os = "macos")]
    if ["/var", "/tmp", "/etc"]
        .iter()
        .any(|root| recorded.starts_with(root))
    {
        return resolved.strip_prefix("/private").ok() == recorded.strip_prefix("/").ok();
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        // canonicalize may expand short names and add the verbatim path prefix.
        // Check every component for reparse points before accepting that spelling.
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        return recorded.is_absolute()
            && recorded.ancestors().all(|component| {
                std::fs::symlink_metadata(component).is_ok_and(|meta| {
                    meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
                })
            })
            && std::fs::canonicalize(recorded).is_ok_and(|p| p == resolved);
    }
    #[cfg(not(windows))]
    false
}
