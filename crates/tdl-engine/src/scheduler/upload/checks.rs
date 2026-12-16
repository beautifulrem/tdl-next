use sha2::{Digest as _, Sha256};
use std::path::Path;
use std::sync::Arc;
use tdl_core::validate_upload_part;
use tdl_protocol::MAX_UPLOAD_PART_SIZE;
use tokio::task::JoinSet;

use crate::CancelToken;
use crate::disk::read_part_at_file;
use crate::error::EngineError;

/// Per-part digests computed during the preflight read; each wire payload is verified
/// against the matching hash before every send so a replaced source can never ship bytes
/// that were never inspected.
#[derive(Debug, Clone)]
pub(crate) struct UploadChecks {
    pub size: u64,
    pub part_size: i32,
    pub hashes: Vec<[u8; 32]>,
}

impl UploadChecks {
    /// Bind the resume state to the ordered, fixed-width digests of all wire parts.
    /// Service uploads already computed them while inspecting the source.
    pub(super) fn parts_digest(&self) -> [u8; 32] {
        Sha256::digest(self.hashes.as_flattened()).into()
    }

    /// Kernel callers may supply only a path. Validate their opened file in
    /// bounded parallel ranges without buffering the whole upload.
    pub(super) async fn inspect(
        file: &Arc<std::fs::File>,
        path: &Path,
        size: u64,
        part_size: i32,
        threads: usize,
        cancel: &CancelToken,
    ) -> Result<Self, EngineError> {
        let count = part_count(size, part_size)? as usize;
        let width = count.div_ceil(threads.max(1)).max(1);
        let mut workers = JoinSet::new();
        for start in (0..count).step_by(width) {
            let file = Arc::clone(file);
            let path = path.to_owned();
            let cancel = cancel.clone();
            workers.spawn(async move {
                let mut hashes = Vec::new();
                for index in start..(start + width).min(count) {
                    if cancel.is_cancelled() {
                        return Err(EngineError::Canceled);
                    }
                    let offset = index as u64 * part_size as u64;
                    let len = (size - offset).min(part_size as u64) as usize;
                    let part =
                        read_part_at_file(Arc::clone(&file), path.clone(), offset, len).await?;
                    hashes.push(<[u8; 32]>::from(Sha256::digest(part)));
                }
                Ok((start, hashes))
            });
        }
        let mut ranges = Vec::new();
        while let Some(result) = workers.join_next().await {
            ranges
                .push(result.map_err(|e| {
                    EngineError::Io(format!("inspect upload source failed: {e}"))
                })??);
        }
        ranges.sort_unstable_by_key(|(start, _)| *start);
        Ok(Self {
            size,
            part_size,
            hashes: ranges.into_iter().flat_map(|(_, hashes)| hashes).collect(),
        })
    }
}

pub(super) fn part_count(size: u64, part_size: i32) -> Result<i32, EngineError> {
    validate_upload_part(part_size, false)?;
    i32::try_from(size.div_ceil(part_size as u64))
        .map_err(|_| EngineError::InvalidInput("upload exceeds maximum part count".into()))
}

pub(crate) fn select_upload_part_size(configured: i32, total_size: u64) -> i32 {
    const TELEGRAM_MAX_UPLOAD_PARTS: u64 = 4000;
    let mut part_size = configured.clamp(1024, MAX_UPLOAD_PART_SIZE);
    if validate_upload_part(part_size, false).is_err() {
        part_size = MAX_UPLOAD_PART_SIZE;
    }
    while total_size.div_ceil(part_size as u64) > TELEGRAM_MAX_UPLOAD_PARTS
        && part_size < MAX_UPLOAD_PART_SIZE
    {
        part_size = (part_size * 2).min(MAX_UPLOAD_PART_SIZE);
    }
    part_size
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_part_size_respects_alignment_and_part_count() {
        assert_eq!(select_upload_part_size(65_536, 1_000_000), 65_536);
        assert_eq!(select_upload_part_size(65_536, 65_536 * 4001), 131_072);
        assert_eq!(
            select_upload_part_size(98_304, 1_000_000),
            MAX_UPLOAD_PART_SIZE
        );
        assert_eq!(
            select_upload_part_size(1025, 1_000_000),
            MAX_UPLOAD_PART_SIZE
        );
    }
}
