use serde::{Deserialize, Serialize};
use tdl_protocol::chunk::MAX_PLANNED_CHUNKS;
use tdl_protocol::{MAX_DOWNLOAD_CHUNK_SIZE, ONE_MIB, validate_download_chunk};

use crate::error::CoreError;

/// Alignment granularity for Telegram `upload.getFile` chunk scheduling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChunkAlign {
    /// Standard 4 KiB alignment (`limit` must divide 1 MiB).
    Standard4KiB,
    /// Precise 1 KiB alignment (`precise = true`).
    Precise1KiB,
}

impl ChunkAlign {
    /// Returns true if this mode uses `precise = true` (1 KiB alignment).
    pub const fn is_precise(self) -> bool {
        matches!(self, Self::Precise1KiB)
    }

    /// Returns the alignment quantum in bytes (`4096` or `1024`).
    pub const fn bytes(self) -> u64 {
        match self {
            Self::Standard4KiB => 4096,
            Self::Precise1KiB => 1024,
        }
    }
}

/// Serializable chunk request specification mirroring [`tdl_protocol::ChunkSpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChunkSpec {
    pub offset: u64,
    pub limit: i32,
    pub precise: bool,
}

impl ChunkSpec {
    /// Validates and constructs a [`ChunkSpec`] via [`tdl_protocol::validate_download_chunk`].
    pub fn new(offset: u64, limit: i32, precise: bool) -> Result<Self, CoreError> {
        let validated = validate_download_chunk(offset, limit, precise)?;
        Ok(Self::from(validated))
    }

    /// Converts into [`tdl_protocol::ChunkSpec`] with validation.
    pub fn to_protocol(self) -> Result<tdl_protocol::ChunkSpec, CoreError> {
        self.try_into()
    }
}

impl From<tdl_protocol::ChunkSpec> for ChunkSpec {
    fn from(spec: tdl_protocol::ChunkSpec) -> Self {
        Self {
            offset: spec.offset,
            limit: spec.limit,
            precise: spec.precise,
        }
    }
}

impl TryFrom<ChunkSpec> for tdl_protocol::ChunkSpec {
    type Error = CoreError;

    fn try_from(spec: ChunkSpec) -> Result<Self, Self::Error> {
        Ok(validate_download_chunk(
            spec.offset,
            spec.limit,
            spec.precise,
        )?)
    }
}

/// Half-open byte interval `[start, end)` with `start < end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

impl ByteRange {
    /// Returns the number of bytes covered by `[start, end)`.
    pub const fn len(self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    /// Returns true if the interval is empty (`start >= end`).
    pub const fn is_empty(self) -> bool {
        self.start >= self.end
    }
}

/// Interval-coalescing bitmap tracking completed byte ranges within `[0, total_size)`.
///
/// Invariant: `ranges` are strictly sorted, non-empty (`start < end <= total_size`),
/// disjoint, and non-adjacent (`ranges[i].end < ranges[i+1].start`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkBitmap {
    total_size: u64,
    ranges: Vec<ByteRange>,
}

impl ChunkBitmap {
    /// Creates an empty bitmap for a file of `total_size` bytes.
    pub fn new(total_size: u64) -> Self {
        Self {
            total_size,
            ranges: Vec::new(),
        }
    }

    /// Reconstructs a [`ChunkBitmap`] from explicit ranges, normalizing and validating bounds.
    pub fn from_ranges(
        total_size: u64,
        ranges: impl IntoIterator<Item = ByteRange>,
    ) -> Result<Self, CoreError> {
        let mut bm = Self::new(total_size);
        for r in ranges {
            if r.start > r.end {
                return Err(CoreError::InvalidChunkSpec(format!(
                    "inverted byte range [{}, {})",
                    r.start, r.end
                )));
            }
            if r.end > total_size {
                return Err(CoreError::InvalidChunkSpec(format!(
                    "range [{}, {}) exceeds total_size {}",
                    r.start, r.end, total_size
                )));
            }
            if r.start < r.end {
                bm.mark_range_done(r.start, r.end - r.start)?;
            }
        }
        Ok(bm)
    }

    /// Returns the total expected file size in bytes.
    pub const fn total_size(&self) -> u64 {
        self.total_size
    }

    /// Returns the sorted, disjoint, non-adjacent completed byte ranges.
    pub fn ranges(&self) -> &[ByteRange] {
        &self.ranges
    }

    /// Marks `[offset, offset + len)` (clamped to `total_size`) as completed and coalesces intervals.
    pub fn mark_range_done(&mut self, offset: u64, len: u64) -> Result<(), CoreError> {
        if len == 0 || offset >= self.total_size {
            return Ok(());
        }
        let end = offset.saturating_add(len).min(self.total_size);
        if end <= offset {
            return Ok(());
        }
        self.insert_coalesced(ByteRange { start: offset, end });
        Ok(())
    }

    fn insert_coalesced(&mut self, mut new_range: ByteRange) {
        let len = self.ranges.len();
        if len == 0 {
            self.ranges.push(new_range);
            return;
        }
        let last = self.ranges[len - 1];
        if new_range.start > last.end {
            self.ranges.push(new_range);
            return;
        }
        if new_range.end >= last.start
            && last.end >= new_range.start
            && (new_range.start >= last.start
                || len == 1
                || self.ranges[len - 2].end < new_range.start)
        {
            let last_mut = &mut self.ranges[len - 1];
            last_mut.start = last.start.min(new_range.start);
            last_mut.end = last.end.max(new_range.end);
            return;
        }

        let pos = self.ranges.partition_point(|r| r.end < new_range.start);
        let mut merge_end = pos;
        while merge_end < self.ranges.len() && self.ranges[merge_end].start <= new_range.end {
            new_range.start = new_range.start.min(self.ranges[merge_end].start);
            new_range.end = new_range.end.max(self.ranges[merge_end].end);
            merge_end += 1;
        }
        if pos == merge_end {
            self.ranges.insert(pos, new_range);
        } else {
            self.ranges[pos] = new_range;
            if merge_end > pos + 1 {
                self.ranges.drain(pos + 1..merge_end);
            }
        }
    }

    /// Merges another bitmap's completed ranges into `self` in `O(N + M)`.
    pub fn merge(&mut self, other: &ChunkBitmap) -> Result<(), CoreError> {
        if self.total_size != other.total_size {
            return Err(CoreError::InvalidChunkSpec(format!(
                "cannot merge bitmaps with different total_size ({} vs {})",
                self.total_size, other.total_size
            )));
        }
        if other.ranges.is_empty() {
            return Ok(());
        }
        if self.ranges.is_empty() {
            self.ranges = other.ranges.clone();
            return Ok(());
        }

        let mut merged: Vec<ByteRange> = Vec::with_capacity(self.ranges.len() + other.ranges.len());
        let mut i = 0;
        let mut j = 0;
        while i < self.ranges.len() || j < other.ranges.len() {
            let candidate = match (self.ranges.get(i), other.ranges.get(j)) {
                (Some(&a), Some(&b)) => {
                    if a.start <= b.start {
                        i += 1;
                        a
                    } else {
                        j += 1;
                        b
                    }
                }
                (Some(&a), None) => {
                    i += 1;
                    a
                }
                (None, Some(&b)) => {
                    j += 1;
                    b
                }
                (None, None) => break,
            };

            if let Some(last) = merged.last_mut()
                && candidate.start <= last.end
            {
                last.end = last.end.max(candidate.end);
            } else {
                merged.push(candidate);
            }
        }
        self.ranges = merged;
        Ok(())
    }

    /// Returns total completed bytes.
    pub fn completed_bytes(&self) -> u64 {
        self.ranges.iter().map(|r| r.len()).sum()
    }

    /// Returns true if the entire `[0, total_size)` range is completed (including `total_size == 0`).
    pub fn is_complete(&self) -> bool {
        self.total_size == 0
            || (self.ranges.len() == 1
                && self.ranges[0]
                    == ByteRange {
                        start: 0,
                        end: self.total_size,
                    })
    }

    /// Returns true if `[offset, offset + len)` (clamped to `total_size`) is completely covered.
    pub fn contains_range(&self, offset: u64, len: u64) -> bool {
        if len == 0 || offset >= self.total_size {
            return true;
        }
        let end = offset.saturating_add(len).min(self.total_size);
        let idx = self.ranges.partition_point(|r| r.start <= offset);
        if idx == 0 {
            return false;
        }
        let prev = self.ranges[idx - 1];
        prev.start <= offset && prev.end >= end
    }

    /// Returns exact missing complement intervals within `[0, total_size)`.
    pub fn missing_ranges(&self) -> Vec<ByteRange> {
        let mut missing = Vec::new();
        let mut cursor = 0u64;
        for &r in &self.ranges {
            if r.start > cursor {
                missing.push(ByteRange {
                    start: cursor,
                    end: r.start,
                });
            }
            cursor = cursor.max(r.end);
        }
        if cursor < self.total_size {
            missing.push(ByteRange {
                start: cursor,
                end: self.total_size,
            });
        }
        missing
    }

    /// Plans protocol-compliant aligned download chunks covering all missing ranges.
    pub fn missing_aligned_chunks(
        &self,
        chunk_size: i32,
        align: ChunkAlign,
    ) -> Result<Vec<ChunkSpec>, CoreError> {
        if self.is_complete() {
            return Ok(Vec::new());
        }
        if i64::try_from(self.total_size).is_err() {
            return Err(CoreError::InvalidChunkSpec(format!(
                "total_size {} exceeds i64::MAX",
                self.total_size
            )));
        }
        let precise = align.is_precise();
        validate_download_chunk(0, chunk_size, precise)?;
        let align_bytes = align.bytes();
        let step = chunk_size as u64;

        let mut planned: Vec<ChunkSpec> = Vec::new();
        let mut covered_up_to = 0u64;

        for gap in self.missing_ranges() {
            let gap_start = gap.start.max(covered_up_to);
            if gap_start >= gap.end {
                continue;
            }
            // Round down start to alignment boundary so protocol validation always passes.
            let mut offset = gap_start - (gap_start % align_bytes);
            if offset < covered_up_to && covered_up_to.is_multiple_of(align_bytes) {
                offset = covered_up_to;
            }

            while offset < gap.end {
                if planned.len() >= MAX_PLANNED_CHUNKS {
                    return Err(CoreError::InvalidChunkSpec(format!(
                        "missing_aligned_chunks exceeded planner cap {MAX_PLANNED_CHUNKS}"
                    )));
                }
                let remaining = gap.end - offset;
                let max_in_block = ONE_MIB - (offset % ONE_MIB);
                let limit_u64 = if remaining >= step {
                    let cap = step.min(max_in_block);
                    if precise {
                        cap
                    } else {
                        (1u64 << cap.ilog2()).max(align_bytes)
                    }
                } else {
                    let aligned = remaining.div_ceil(align_bytes) * align_bytes;
                    if precise {
                        aligned.min(step).min(max_in_block)
                    } else {
                        let mut cand = align_bytes;
                        while cand < aligned && cand < step {
                            cand *= 2;
                        }
                        let cap = cand.min(step).min(max_in_block);
                        (1u64 << cap.ilog2()).max(align_bytes)
                    }
                };
                let limit_i32 = i32::try_from(limit_u64).map_err(|_| {
                    CoreError::InvalidChunkSpec("chunk limit exceeds i32::MAX".to_string())
                })?;
                let spec = ChunkSpec::new(offset, limit_i32.min(MAX_DOWNLOAD_CHUNK_SIZE), precise)?;
                offset = offset.checked_add(spec.limit as u64).ok_or_else(|| {
                    CoreError::InvalidChunkSpec("chunk cursor overflow".to_string())
                })?;
                covered_up_to = covered_up_to.max(offset);
                planned.push(spec);
            }
        }

        Ok(planned)
    }

    /// Serializes ranges as packed little-endian `(start: u64, end: u64)` pairs.
    pub fn to_compact_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.ranges.len() * 16);
        for r in &self.ranges {
            out.extend_from_slice(&r.start.to_le_bytes());
            out.extend_from_slice(&r.end.to_le_bytes());
        }
        out
    }

    /// Decodes compact `(start: u64, end: u64)` pairs and validates strict sorted/disjoint invariants.
    pub fn from_compact_bytes(total_size: u64, data: &[u8]) -> Result<Self, CoreError> {
        if !data.len().is_multiple_of(16) {
            return Err(CoreError::InvalidChunkSpec(format!(
                "compact bitmap byte length {} is not a multiple of 16",
                data.len()
            )));
        }
        let mut ranges = Vec::with_capacity(data.len() / 16);
        let mut prev_end: Option<u64> = None;

        for pair in data.as_chunks::<16>().0 {
            let mut s_buf = [0u8; 8];
            let mut e_buf = [0u8; 8];
            s_buf.copy_from_slice(&pair[0..8]);
            e_buf.copy_from_slice(&pair[8..16]);
            let start = u64::from_le_bytes(s_buf);
            let end = u64::from_le_bytes(e_buf);
            if start >= end || end > total_size {
                return Err(CoreError::InvalidChunkSpec(format!(
                    "compact bitmap range [{start}, {end}) out of bounds for total_size {total_size}"
                )));
            }
            if let Some(pe) = prev_end
                && start <= pe
            {
                return Err(CoreError::InvalidChunkSpec(format!(
                    "compact bitmap ranges not strictly sorted/non-adjacent ({pe} vs {start})"
                )));
            }
            prev_end = Some(end);
            ranges.push(ByteRange { start, end });
        }

        Ok(Self { total_size, ranges })
    }

    /// Encodes fixed-size chunk completion as a bitset (LSB-first per byte).
    pub fn to_grid_bitset(&self, chunk_size: u32) -> Result<Vec<u8>, CoreError> {
        if chunk_size == 0 {
            return Err(CoreError::InvalidChunkSpec(
                "grid bitset chunk_size must be positive".to_string(),
            ));
        }
        if self.total_size == 0 {
            return Ok(Vec::new());
        }
        let step = chunk_size as u64;
        let num_chunks = self.total_size.div_ceil(step);
        let byte_len = usize::try_from(num_chunks.div_ceil(8)).map_err(|_| {
            CoreError::InvalidChunkSpec("grid bitset size overflows usize".to_string())
        })?;
        let mut out = vec![0u8; byte_len];

        for idx in 0..num_chunks {
            let start = idx * step;
            let len = (self.total_size - start).min(step);
            if self.contains_range(start, len) {
                let byte_idx = (idx / 8) as usize;
                let bit_idx = (idx % 8) as u8;
                out[byte_idx] |= 1 << bit_idx;
            }
        }
        Ok(out)
    }

    /// Decodes a fixed-size chunk bitset into a [`ChunkBitmap`].
    pub fn from_grid_bitset(
        total_size: u64,
        chunk_size: u32,
        bytes: &[u8],
    ) -> Result<Self, CoreError> {
        if chunk_size == 0 {
            return Err(CoreError::InvalidChunkSpec(
                "grid bitset chunk_size must be positive".to_string(),
            ));
        }
        if total_size == 0 {
            return if bytes.is_empty() {
                Ok(Self::new(0))
            } else {
                Err(CoreError::InvalidChunkSpec(
                    "non-empty grid bitset for zero-byte file".to_string(),
                ))
            };
        }

        let step = chunk_size as u64;
        let num_chunks = total_size.div_ceil(step);
        let expected_bytes = usize::try_from(num_chunks.div_ceil(8)).map_err(|_| {
            CoreError::InvalidChunkSpec("grid bitset size overflows usize".to_string())
        })?;
        if bytes.len() != expected_bytes {
            return Err(CoreError::InvalidChunkSpec(format!(
                "grid bitset length {} does not match expected {} for total_size {} and chunk_size {}",
                bytes.len(),
                expected_bytes,
                total_size,
                chunk_size
            )));
        }

        let mut bm = Self::new(total_size);
        for idx in 0..num_chunks {
            let byte_idx = (idx / 8) as usize;
            let bit_idx = (idx % 8) as u8;
            if (bytes[byte_idx] & (1 << bit_idx)) != 0 {
                let start = idx * step;
                let len = (total_size - start).min(step);
                bm.mark_range_done(start, len)?;
            }
        }
        Ok(bm)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn coalesces_overlapping_and_adjacent_ranges() {
        let mut bm = ChunkBitmap::new(10_000);
        bm.mark_range_done(4096, 4096).expect("mark");
        bm.mark_range_done(0, 4096).expect("mark");
        assert_eq!(
            bm.ranges(),
            &[ByteRange {
                start: 0,
                end: 8192
            }]
        );
        assert_eq!(bm.completed_bytes(), 8192);
        assert_eq!(
            bm.missing_ranges(),
            vec![ByteRange {
                start: 8192,
                end: 10_000
            }]
        );
        assert!(!bm.is_complete());
        bm.mark_range_done(8000, 5000).expect("clamp");
        assert!(bm.is_complete());
        assert!(bm.missing_ranges().is_empty());
    }

    #[test]
    fn zero_byte_bitmap_is_complete() {
        let bm = ChunkBitmap::new(0);
        assert!(bm.is_complete());
        assert_eq!(bm.completed_bytes(), 0);
        assert!(bm.missing_ranges().is_empty());
        assert!(
            bm.missing_aligned_chunks(524_288, ChunkAlign::Standard4KiB)
                .expect("chunks")
                .is_empty()
        );
    }

    #[test]
    fn unaligned_mid_file_gap_rounds_down_to_valid_alignment() {
        let mut bm = ChunkBitmap::new(20_000);
        bm.mark_range_done(0, 5000).expect("mark");
        let chunks = bm
            .missing_aligned_chunks(8192, ChunkAlign::Standard4KiB)
            .expect("chunks");
        assert!(!chunks.is_empty());
        assert_eq!(chunks[0].offset, 4096);
        for c in &chunks {
            assert!(validate_download_chunk(c.offset, c.limit, false).is_ok());
        }
    }

    #[test]
    fn partial_resume_standard_4kib_handles_all_challenger_and_reviewer_gaps() {
        let total_size = 2_000_000u64;
        let chunk_size = 524_288i32;

        let cases: &[&[(u64, u64)]] = &[
            &[(0, 4096)],
            &[(0, 500_000)],
            &[(0, 528_384)],
            &[(0, ONE_MIB - 12_288)],
            &[(100_000, 150_000)],
            &[(0, 12_288)],
        ];

        for done_ranges in cases {
            let mut bm = ChunkBitmap::new(total_size);
            for &(start, end) in *done_ranges {
                bm.mark_range_done(start, end - start).expect("mark");
            }
            let chunks = bm
                .missing_aligned_chunks(chunk_size, ChunkAlign::Standard4KiB)
                .unwrap_or_else(|e| panic!("failed for done={done_ranges:?}: {e}"));
            assert!(!chunks.is_empty());

            let mut covered = ChunkBitmap::new(total_size);
            let mut prev_end = 0u64;
            for spec in &chunks {
                assert!(validate_download_chunk(spec.offset, spec.limit, false).is_ok());
                let end_incl = spec.offset + (spec.limit as u64) - 1;
                assert_eq!(spec.offset / ONE_MIB, end_incl / ONE_MIB);
                assert!(spec.offset >= prev_end);
                prev_end = spec.offset + (spec.limit as u64);
                covered
                    .mark_range_done(spec.offset, spec.limit as u64)
                    .expect("cover");
            }
            for gap in bm.missing_ranges() {
                assert!(
                    covered.contains_range(gap.start, gap.len()),
                    "gap [{}, {}) not covered for done={done_ranges:?}",
                    gap.start,
                    gap.end
                );
            }
        }
    }

    #[test]
    fn missing_aligned_chunks_enforces_max_planned_chunks() {
        // 10 GiB file with 4 KiB chunks would require 2_621_440 chunks (> MAX_PLANNED_CHUNKS = 2_097_152).
        let bm = ChunkBitmap::new(10 * 1024 * ONE_MIB);
        let err = bm
            .missing_aligned_chunks(4096, ChunkAlign::Standard4KiB)
            .expect_err("must reject exceeding MAX_PLANNED_CHUNKS");
        assert!(matches!(err, CoreError::InvalidChunkSpec(_)));
    }

    #[test]
    fn chunk_bitmap_coalesces_sequential_out_of_order_and_bridging_ranges() {
        let mut bm = ChunkBitmap::new(4096);
        // Sequential append fast-path + contiguous tail coalesce
        bm.mark_range_done(0, 512).expect("mark 0..512");
        bm.mark_range_done(512, 512).expect("mark 512..1024");
        assert_eq!(
            bm.ranges(),
            &[ByteRange {
                start: 0,
                end: 1024
            }]
        );

        // Disjoint append
        bm.mark_range_done(2048, 512).expect("mark 2048..2560");
        bm.mark_range_done(3072, 512).expect("mark 3072..3584");
        assert_eq!(
            bm.ranges(),
            &[
                ByteRange {
                    start: 0,
                    end: 1024
                },
                ByteRange {
                    start: 2048,
                    end: 2560
                },
                ByteRange {
                    start: 3072,
                    end: 3584
                },
            ]
        );

        // Tail overlap extending left past last.start but after prev.end
        bm.mark_range_done(2800, 400).expect("mark 2800..3200");
        assert_eq!(
            bm.ranges(),
            &[
                ByteRange {
                    start: 0,
                    end: 1024
                },
                ByteRange {
                    start: 2048,
                    end: 2560
                },
                ByteRange {
                    start: 2800,
                    end: 3584
                },
            ]
        );

        // Out-of-order range bridging multiple gaps into one range
        bm.mark_range_done(1024, 1800).expect("mark 1024..2824");
        assert_eq!(
            bm.ranges(),
            &[ByteRange {
                start: 0,
                end: 3584
            }]
        );
        assert_eq!(bm.completed_bytes(), 3584);
    }

    proptest! {
        #[test]
        fn chunk_spec_protocol_parity(
            total_size in 1u64..(12 * ONE_MIB),
            shift in 2u32..=7u32,
            precise in any::<bool>(),
            done_ops in proptest::collection::vec((0u64..(12 * ONE_MIB), 0u64..(2 * ONE_MIB)), 0..16),
        ) {
            let chunk_size = 1024i32 << shift;
            let align = if precise { ChunkAlign::Precise1KiB } else { ChunkAlign::Standard4KiB };
            let mut bm = ChunkBitmap::new(total_size);
            for (off, len) in done_ops {
                bm.mark_range_done(off, len).expect("mark");
            }
            let chunks = bm.missing_aligned_chunks(chunk_size, align).expect("plan");
            let mut covered = ChunkBitmap::new(total_size);
            let mut prev_end = 0u64;
            for spec in &chunks {
                prop_assert!(spec.offset >= prev_end);
                prop_assert!(validate_download_chunk(spec.offset, spec.limit, precise).is_ok());
                let end_incl = spec.offset + (spec.limit as u64) - 1;
                prop_assert_eq!(spec.offset / ONE_MIB, end_incl / ONE_MIB);
                let proto: tdl_protocol::ChunkSpec = (*spec).try_into().expect("proto");
                let back = ChunkSpec::from(proto);
                prop_assert_eq!(*spec, back);
                prev_end = spec.offset + (spec.limit as u64);
                covered.mark_range_done(spec.offset, spec.limit as u64).expect("cover");
            }
            for gap in bm.missing_ranges() {
                prop_assert!(covered.contains_range(gap.start, gap.len()));
            }
        }

        #[test]
        fn bitmap_range_merge_and_complement(
            total_size in 0u64..100_000,
            ops_a in proptest::collection::vec((0u64..105_000, 0u64..20_000), 0..25),
            ops_b in proptest::collection::vec((0u64..105_000, 0u64..20_000), 0..25),
        ) {
            let mut a = ChunkBitmap::new(total_size);
            for (off, len) in ops_a {
                a.mark_range_done(off, len).expect("mark a");
            }
            let mut b = ChunkBitmap::new(total_size);
            for (off, len) in ops_b {
                b.mark_range_done(off, len).expect("mark b");
            }

            a.merge(&b).expect("merge");

            for w in a.ranges().windows(2) {
                prop_assert!(w[0].start < w[0].end);
                prop_assert!(w[0].end < w[1].start);
            }
            if let Some(last) = a.ranges().last() {
                prop_assert!(last.end <= total_size);
            }
            let missing_sum: u64 = a.missing_ranges().iter().map(|r| r.len()).sum();
            prop_assert!(a.completed_bytes() <= total_size);
            prop_assert_eq!(a.completed_bytes() + missing_sum, total_size);
            prop_assert_eq!(a.is_complete(), a.completed_bytes() == total_size);
        }

        #[test]
        fn bitmap_compact_and_bitset_roundtrip(
            total_size in 0u64..65_536,
            ops in proptest::collection::vec((0u64..65_536, 0u64..8192), 0..20),
            junk in proptest::collection::vec(any::<u8>(), 0..128),
        ) {
            let mut bm = ChunkBitmap::new(total_size);
            for (off, len) in ops {
                bm.mark_range_done(off, len).expect("mark");
            }
            let compact = bm.to_compact_bytes();
            let decoded = ChunkBitmap::from_compact_bytes(total_size, &compact).expect("decode compact");
            prop_assert_eq!(&bm, &decoded);

            let chunk_size = 4096u32;
            let bitset = bm.to_grid_bitset(chunk_size).expect("to_grid_bitset");
            let from_grid = ChunkBitmap::from_grid_bitset(total_size, chunk_size, &bitset).expect("from_grid_bitset");
            let num_chunks = total_size.div_ceil(chunk_size as u64);
            for idx in 0..num_chunks {
                let start = idx * (chunk_size as u64);
                let len = (total_size - start).min(chunk_size as u64);
                prop_assert_eq!(bm.contains_range(start, len), from_grid.contains_range(start, len));
            }

            // Arbitrary junk must never panic
            let _ = ChunkBitmap::from_compact_bytes(total_size, &junk);
            let _ = ChunkBitmap::from_grid_bitset(total_size, chunk_size, &junk);
        }
    }
}
