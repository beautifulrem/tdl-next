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

/// Maximum number of chunks a download planner may materialize in memory at once.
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
    if !is_last && part_size % 1024 != 0 {
        return Err(ProtocolError::InvalidChunkSpec(format!(
            "non-final upload part size {part_size} must be divisible by 1024"
        )));
    }
    if !is_last && MAX_UPLOAD_PART_SIZE % part_size != 0 {
        return Err(ProtocolError::InvalidChunkSpec(format!(
            "non-final upload part size {part_size} must divide {MAX_UPLOAD_PART_SIZE}"
        )));
    }
    Ok(())
}

/// Returns true when the total file size requires `upload.saveBigFilePart` (`> 10 MiB`).
pub fn should_use_big_file(total_size: u64) -> bool {
    total_size > BIG_FILE_THRESHOLD
}

#[cfg(test)]
mod tests {
    use grammers_mtproto::MAX_REQUEST_SIZE;
    use grammers_tl_types::{self as tl, Serializable as _};
    use proptest::prelude::*;

    use super::*;

    /// Serialized size of an `upload.getFile` response carrying `part_len` bytes, including
    /// the `rpc_result#f35c6d01` constructor (4 B) and `req_msg_id` (8 B) that wrap it.
    fn rpc_result_len_for_file_part(part_len: usize) -> usize {
        let file = tl::enums::upload::File::File(tl::types::upload::File {
            r#type: tl::enums::storage::FileType::FilePartial,
            mtime: 1_700_000_000,
            bytes: vec![0u8; part_len],
        });
        12 + file.to_bytes().len()
    }

    #[test]
    fn one_mib_file_part_overflows_the_mtproto_frame_and_512_kib_fits() {
        assert!(
            rpc_result_len_for_file_part(ONE_MIB as usize) > MAX_REQUEST_SIZE,
            "1 MiB response must exceed grammers-mtproto MAX_REQUEST_SIZE"
        );
        assert!(
            rpc_result_len_for_file_part(MAX_DOWNLOAD_CHUNK_SIZE as usize) <= MAX_REQUEST_SIZE,
            "a MAX_DOWNLOAD_CHUNK_SIZE response must fit in one grammers-mtproto frame"
        );
    }

    #[test]
    fn rejects_one_mib_chunk_and_accepts_512_kib() {
        assert!(matches!(
            validate_download_chunk(0, 1_048_576, false),
            Err(ProtocolError::InvalidChunkSpec(_))
        ));
        assert!(matches!(
            validate_download_chunk(0, 1_048_576, true),
            Err(ProtocolError::InvalidChunkSpec(_))
        ));
        assert!(validate_download_chunk(0, MAX_DOWNLOAD_CHUNK_SIZE, false).is_ok());
        assert!(validate_download_chunk(524_288, MAX_DOWNLOAD_CHUNK_SIZE, false).is_ok());
    }

    #[test]
    fn rejects_crossing_1mib_boundary() {
        assert!(matches!(
            validate_download_chunk(1_044_480, 8192, false),
            Err(ProtocolError::InvalidChunkSpec(_))
        ));
        assert!(validate_download_chunk(1_044_480, 4096, false).is_ok());
        assert!(matches!(
            validate_download_chunk(1_047_552, 2048, true),
            Err(ProtocolError::InvalidChunkSpec(_))
        ));
    }

    #[test]
    fn upload_part_and_big_file_threshold() {
        assert!(!should_use_big_file(BIG_FILE_THRESHOLD));
        assert!(should_use_big_file(BIG_FILE_THRESHOLD + 1));
        assert!(validate_upload_part(524_288, false).is_ok());
        assert!(validate_upload_part(131_072, false).is_ok());
        for kib in 1_i32..=512 {
            assert_eq!(
                validate_upload_part(kib * 1024, false).is_ok(),
                512 % kib == 0,
                "{kib} KiB"
            );
        }
        assert!(validate_upload_part(98_304, true).is_ok());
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
    }
}
