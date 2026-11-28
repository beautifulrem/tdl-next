use crate::error::ProtocolError;

/// Maximum download chunk size allowed on unpatched `grammers-mtproto 0.12.0` (512 KiB).
///
/// Upstream `grammers-mtproto` enforces `Message::MAX_BODY_SIZE = 1_044_368`, which
/// panics when deserializing full 1 MiB (`1_048_576`-byte) `upload.getFile` responses
/// (`1_048_604` serialized bytes).
pub const MAX_DOWNLOAD_CHUNK_SIZE: i32 = 524_288;

/// Maximum upload part size allowed by Telegram (`512 KiB`).
pub const MAX_UPLOAD_PART_SIZE: i32 = 524_288;

/// Threshold above which `upload.saveBigFilePart` must be used (`10 MiB`).
pub const BIG_FILE_THRESHOLD: u64 = 10_485_760;

/// Single 1 MiB boundary alignment block size.
pub const ONE_MIB: u64 = 1_048_576;

/// Maximum number of chunks `plan_download_chunks` will materialize in memory at once.
pub const MAX_PLANNED_CHUNKS: usize = 2_097_152;

/// Validated chunk request specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkSpec {
    pub offset: u64,
    pub limit: i32,
    pub precise: bool,
}

/// Validates a `upload.getFile` / `upload.getCdnFile` chunk request against
/// Telegram protocol alignment rules and `tdl-protocol`'s 512 KiB safe ceiling.
pub fn validate_download_chunk(
    offset: u64,
    limit: i32,
    precise: bool,
) -> Result<ChunkSpec, ProtocolError> {
    if limit <= 0 {
        return Err(ProtocolError::InvalidChunkSpec(format!(
            "chunk limit must be positive, got {limit}"
        )));
    }
    if limit > MAX_DOWNLOAD_CHUNK_SIZE {
        return Err(ProtocolError::InvalidChunkSpec(format!(
            "chunk limit {limit} exceeds safe ceiling {MAX_DOWNLOAD_CHUNK_SIZE}"
        )));
    }

    if i64::try_from(offset).is_err() {
        return Err(ProtocolError::InvalidChunkSpec(format!(
            "offset {offset} exceeds i64::MAX"
        )));
    }

    let limit_u64 = limit as u64;
    if precise {
        if !offset.is_multiple_of(1024) {
            return Err(ProtocolError::InvalidChunkSpec(format!(
                "precise offset {offset} must be divisible by 1024"
            )));
        }
        if !limit_u64.is_multiple_of(1024) {
            return Err(ProtocolError::InvalidChunkSpec(format!(
                "precise limit {limit} must be divisible by 1024"
            )));
        }
    } else {
        if !offset.is_multiple_of(4096) {
            return Err(ProtocolError::InvalidChunkSpec(format!(
                "offset {offset} must be divisible by 4096"
            )));
        }
        if !limit_u64.is_multiple_of(4096) {
            return Err(ProtocolError::InvalidChunkSpec(format!(
                "limit {limit} must be divisible by 4096"
            )));
        }
        if !ONE_MIB.is_multiple_of(limit_u64) {
            return Err(ProtocolError::InvalidChunkSpec(format!(
                "limit {limit} must divide 1 MiB ({ONE_MIB})"
            )));
        }
    }

    // Single 1 MiB boundary invariant: [offset, offset + limit - 1] cannot span across 1 MiB blocks
    // or overflow u64 / i64::MAX.
    let end_inclusive = offset.checked_add(limit_u64 - 1).ok_or_else(|| {
        ProtocolError::InvalidChunkSpec(format!("offset {offset} + limit {limit} overflows u64"))
    })?;
    if i64::try_from(end_inclusive).is_err() {
        return Err(ProtocolError::InvalidChunkSpec(format!(
            "chunk end {end_inclusive} exceeds i64::MAX"
        )));
    }
    let start_block = offset / ONE_MIB;
    let end_block = end_inclusive / ONE_MIB;
    if start_block != end_block {
        return Err(ProtocolError::InvalidChunkSpec(format!(
            "range [{offset}, {}) crosses a 1 MiB boundary",
            end_inclusive + 1
        )));
    }

    Ok(ChunkSpec {
        offset,
        limit,
        precise,
    })
}

/// Validates an upload part size per Telegram's `upload.saveFilePart` / `saveBigFilePart` rules.
pub fn validate_upload_part(part_size: i32, is_last: bool) -> Result<(), ProtocolError> {
    if part_size <= 0 || part_size > MAX_UPLOAD_PART_SIZE {
        return Err(ProtocolError::InvalidChunkSpec(format!(
            "upload part size {part_size} must be in 1..={MAX_UPLOAD_PART_SIZE}"
        )));
    }
    if !is_last {
        if part_size % 1024 != 0 {
            return Err(ProtocolError::InvalidChunkSpec(format!(
                "non-final upload part size {part_size} must be divisible by 1024"
            )));
        }
        if MAX_UPLOAD_PART_SIZE % part_size != 0 {
            return Err(ProtocolError::InvalidChunkSpec(format!(
                "non-final upload part size {part_size} must divide {MAX_UPLOAD_PART_SIZE}"
            )));
        }
    }
    Ok(())
}

/// Returns true when the total file size requires `upload.saveBigFilePart` (`> 10 MiB`).
pub fn should_use_big_file(total_size: u64) -> bool {
    total_size > BIG_FILE_THRESHOLD
}

/// Plans aligned download chunks for a known `total_size`.
pub fn plan_download_chunks(
    total_size: u64,
    chunk_size: i32,
    precise: bool,
) -> Result<Vec<ChunkSpec>, ProtocolError> {
    if total_size == 0 {
        return Ok(Vec::new());
    }
    if i64::try_from(total_size).is_err() {
        return Err(ProtocolError::InvalidChunkSpec(format!(
            "total_size {total_size} exceeds i64::MAX"
        )));
    }
    // Validate base chunk size against offset 0 first.
    validate_download_chunk(0, chunk_size, precise)?;

    let step = chunk_size as u64;
    let estimated_chunks = total_size.div_ceil(step);
    if estimated_chunks > MAX_PLANNED_CHUNKS as u64 {
        return Err(ProtocolError::InvalidChunkSpec(format!(
            "total_size {total_size} with chunk_size {chunk_size} requires {estimated_chunks} chunks, exceeding planner cap {MAX_PLANNED_CHUNKS}"
        )));
    }

    let mut chunks = Vec::with_capacity(estimated_chunks as usize);
    let mut offset = 0u64;
    while offset < total_size {
        let remaining = total_size - offset;
        let max_in_block = ONE_MIB - (offset % ONE_MIB);
        let limit = if remaining >= step {
            step.min(max_in_block) as i32
        } else {
            let align = if precise { 1024u64 } else { 4096u64 };
            let aligned = remaining.div_ceil(align) * align;
            // For non-precise mode, Telegram requires 1 MiB % limit == 0.
            let final_limit = if precise {
                aligned.min(step).min(max_in_block)
            } else {
                let mut cand = align;
                while cand < aligned && cand < step {
                    cand *= 2;
                }
                cand.min(step).min(max_in_block)
            };
            final_limit as i32
        };
        chunks.push(validate_download_chunk(offset, limit, precise)?);
        offset += limit as u64;
    }
    Ok(chunks)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn rejects_one_mib_chunk_and_accepts_512_kib() {
        assert!(validate_download_chunk(0, 1_048_576, false).is_err());
        assert!(validate_download_chunk(0, 1_048_576, true).is_err());
        assert!(validate_download_chunk(0, MAX_DOWNLOAD_CHUNK_SIZE, false).is_ok());
        assert!(validate_download_chunk(524_288, MAX_DOWNLOAD_CHUNK_SIZE, false).is_ok());
    }

    #[test]
    fn rejects_crossing_1mib_boundary() {
        assert!(validate_download_chunk(1_044_480, 8192, false).is_err());
        assert!(validate_download_chunk(1_044_480, 4096, false).is_ok());
        assert!(validate_download_chunk(1_047_552, 2048, true).is_err());
    }

    #[test]
    fn upload_part_and_big_file_threshold() {
        assert!(!should_use_big_file(BIG_FILE_THRESHOLD));
        assert!(should_use_big_file(BIG_FILE_THRESHOLD + 1));
        assert!(validate_upload_part(524_288, false).is_ok());
        assert!(validate_upload_part(131_072, false).is_ok());
        assert!(validate_upload_part(123, true).is_ok());
        assert!(validate_upload_part(123, false).is_err());
        assert!(validate_upload_part(524_288 + 1024, false).is_err());
    }

    #[test]
    fn rejects_u64_overflow_and_i64_max_exceeded_without_panicking() {
        assert!(matches!(
            validate_download_chunk(u64::MAX - 4095, 8192, false),
            Err(ProtocolError::InvalidChunkSpec(_))
        ));
        assert!(matches!(
            validate_download_chunk((i64::MAX as u64) + 1, 4096, false),
            Err(ProtocolError::InvalidChunkSpec(_))
        ));
        assert!(matches!(
            validate_download_chunk((i64::MAX as u64) - 4095, 8192, false),
            Err(ProtocolError::InvalidChunkSpec(_))
        ));
        assert!(matches!(
            plan_download_chunks((i64::MAX as u64) + 1, 524_288, false),
            Err(ProtocolError::InvalidChunkSpec(_))
        ));
        assert!(matches!(
            plan_download_chunks(i64::MAX as u64, 524_288, false),
            Err(ProtocolError::InvalidChunkSpec(_))
        ));
    }

    proptest! {
        #[test]
        fn valid_non_precise_chunks_respect_all_invariants(
            block in 0u64..1000,
            shift in 2u32..=7u32, // 4 KiB .. 512 KiB (powers of 2 dividing 1 MiB and <= 512 KiB)
            slot in 0u64..256,
        ) {
            let limit = 1024i32 << shift; // 4096 ..= 524_288
            let offset = block * ONE_MIB + (slot * 4096) % ONE_MIB;
            let same_block = offset / ONE_MIB == (offset + limit as u64 - 1) / ONE_MIB;
            let res = validate_download_chunk(offset, limit, false);
            prop_assert_eq!(res.is_ok(), same_block);
        }

        #[test]
        fn planned_chunks_cover_entire_file_without_crossing_boundary(
            total_size in 1u64..(20 * ONE_MIB),
            shift in 2u32..=7u32,
            precise in any::<bool>(),
        ) {
            let chunk_size = 1024i32 << shift;
            let plan = plan_download_chunks(total_size, chunk_size, precise).expect("plan chunks");
            let mut cursor = 0u64;
            for spec in &plan {
                prop_assert_eq!(spec.offset, cursor);
                prop_assert!(validate_download_chunk(spec.offset, spec.limit, precise).is_ok());
                cursor += spec.limit as u64;
            }
            prop_assert!(cursor >= total_size);
        }
    }
}
