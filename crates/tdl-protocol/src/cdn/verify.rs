use aes::cipher::{KeyIvInit, StreamCipher};
use sha2::{Digest as _, Sha256};

use crate::chunk::{MAX_DOWNLOAD_CHUNK_SIZE, ONE_MIB, validate_download_chunk};
use crate::error::ProtocolError;
use crate::types::FileHashEntry;

type Aes256Ctr = ctr::Ctr128BE<aes::Aes256>;

/// Decrypts an encrypted CDN file chunk using AES-256-CTR.
///
/// Per <https://core.telegram.org/cdn>: the last 4 bytes of `base_iv` (`iv[12..16]`)
/// are **replaced** (not added) with the big-endian 32-bit block counter `(offset / 16)`.
#[cfg(test)]
fn decrypt_cdn_chunk(
    key: &[u8; 32],
    base_iv: &[u8; 16],
    offset: u64,
    ciphertext: &[u8],
) -> Result<Vec<u8>, ProtocolError> {
    let mut plaintext = ciphertext.to_vec();
    decrypt_cdn_chunk_in_place(key, base_iv, offset, &mut plaintext)?;
    Ok(plaintext)
}

pub(crate) fn decrypt_cdn_chunk_in_place(
    key: &[u8; 32],
    base_iv: &[u8; 16],
    offset: u64,
    buf: &mut [u8],
) -> Result<(), ProtocolError> {
    if !offset.is_multiple_of(16) {
        return Err(ProtocolError::InvalidChunkSpec(format!(
            "CDN offset {offset} must be 16-byte block aligned"
        )));
    }
    let block_index = u32::try_from(offset / 16).map_err(|_| {
        ProtocolError::InvalidChunkSpec(format!(
            "CDN offset {offset} exceeds AES-CTR 32-bit block counter"
        ))
    })?;

    let mut iv = *base_iv;
    iv[12..16].copy_from_slice(&block_index.to_be_bytes());

    let mut cipher = Aes256Ctr::new(key.into(), &iv.into());
    cipher.apply_keystream(buf);
    Ok(())
}

/// Verifies decrypted CDN plaintext against Telegram `FileHash` SHA-256 blocks.
///
/// Returns `Err(ProtocolError::CdnHashMismatch)` on any mismatch or missing block coverage.
pub(crate) fn verify_cdn_hashes(
    offset: u64,
    plaintext: &[u8],
    hashes: &[FileHashEntry],
) -> Result<(), ProtocolError> {
    if plaintext.is_empty() {
        if let Some(covering) = hashes
            .iter()
            .find(|h| h.limit > 0 && offset < h.offset.saturating_add(h.limit as u64))
        {
            return Err(ProtocolError::CdnHashMismatch {
                offset,
                limit: covering.limit as usize,
            });
        }
        return Ok(());
    }
    let Some(end) = offset.checked_add(plaintext.len() as u64) else {
        return Err(ProtocolError::CdnHashMismatch {
            offset,
            limit: plaintext.len(),
        });
    };

    let mut covered_until = offset;
    let mut matching: Vec<&FileHashEntry> = hashes
        .iter()
        .filter(|h| {
            let h_end = h.offset.saturating_add(h.limit.max(0) as u64);
            h.limit > 0 && h_end > offset && h.offset < end
        })
        .collect();
    matching.sort_by_key(|h| (h.offset, h.limit));

    if matching.is_empty() {
        return Err(ProtocolError::CdnHashMismatch {
            offset,
            limit: plaintext.len(),
        });
    }

    for entry in matching {
        let h_end = entry.offset.saturating_add(entry.limit as u64);
        if entry.offset > covered_until {
            return Err(ProtocolError::CdnHashMismatch {
                offset: covered_until,
                limit: (entry.offset - covered_until) as usize,
            });
        }
        if entry.offset >= offset && h_end <= end {
            let rel_start = (entry.offset - offset) as usize;
            let rel_end = (h_end - offset) as usize;
            let digest: [u8; 32] = Sha256::digest(&plaintext[rel_start..rel_end]).into();
            if digest != entry.hash {
                return Err(ProtocolError::CdnHashMismatch {
                    offset: entry.offset,
                    limit: entry.limit as usize,
                });
            }
            covered_until = covered_until.max(h_end);
        }
    }

    if covered_until < end {
        return Err(ProtocolError::CdnHashMismatch {
            offset: covered_until,
            limit: (end - covered_until) as usize,
        });
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HashCoverage {
    Complete {
        fetch_start: u64,
        fetch_end: u64,
    },
    Partial {
        fetch_start: u64,
        covered_until: u64,
    },
    Missing,
}

pub(super) fn classify_hash_coverage(
    offset: u64,
    req_end: u64,
    hashes: &[FileHashEntry],
) -> HashCoverage {
    let mut matching: Vec<&FileHashEntry> = hashes
        .iter()
        .filter(|h| {
            let h_end = h.offset.saturating_add(h.limit.max(0) as u64);
            h.limit > 0 && h_end > offset && h.offset < req_end
        })
        .collect();
    matching.sort_by_key(|h| (h.offset, h.limit));

    let Some(first) = matching.first() else {
        return HashCoverage::Missing;
    };
    if first.offset > offset {
        return HashCoverage::Missing;
    }

    let fetch_start = first.offset;
    let mut covered_until = fetch_start;
    for entry in matching {
        if entry.offset > covered_until {
            return HashCoverage::Missing;
        }
        let h_end = entry.offset.saturating_add(entry.limit as u64);
        covered_until = covered_until.max(h_end);
    }

    if covered_until >= req_end {
        HashCoverage::Complete {
            fetch_start,
            fetch_end: covered_until,
        }
    } else if covered_until > offset {
        HashCoverage::Partial {
            fetch_start,
            covered_until,
        }
    } else {
        HashCoverage::Missing
    }
}

/// Merges `incoming` CDN `FileHashEntry` ranges into `hashes`, replacing any existing
/// entry whose byte interval `[offset, offset + limit)` overlaps an incoming authoritative
/// entry, and keeps `hashes` sorted by `(offset, limit)`.
pub(super) fn merge_authoritative_hashes(
    hashes: &mut Vec<FileHashEntry>,
    incoming: impl IntoIterator<Item = FileHashEntry>,
) {
    for entry in incoming {
        if entry.limit <= 0 {
            continue;
        }
        let inc_start = entry.offset;
        let inc_end = entry.offset.saturating_add(entry.limit as u64);
        hashes.retain(|h| {
            if h.limit <= 0 {
                return false;
            }
            let h_end = h.offset.saturating_add(h.limit as u64);
            h_end <= inc_start || h.offset >= inc_end
        });
        hashes.push(entry);
    }
    hashes.sort_by_key(|h| (h.offset, h.limit));
}

/// Splits `[fetch_start, fetch_end)` into `upload.getCdnFile` requests that strictly
/// satisfy `validate_download_chunk` (4 KiB / 1 MiB / `MAX_DOWNLOAD_CHUNK_SIZE`).
pub(super) fn plan_cdn_fetch_subchunks(
    fetch_start: u64,
    fetch_end: u64,
) -> Result<Vec<(u64, i32)>, ProtocolError> {
    if fetch_start >= fetch_end {
        return Ok(Vec::new());
    }
    if !fetch_start.is_multiple_of(4096) {
        return Err(ProtocolError::CdnHashMismatch {
            offset: fetch_start,
            limit: (fetch_end - fetch_start).min(i32::MAX as u64) as usize,
        });
    }
    let mut out = Vec::new();
    let mut cur = fetch_start;
    while cur < fetch_end {
        let remaining = fetch_end - cur;
        let max_in_block = ONE_MIB - (cur % ONE_MIB);
        if !cur.is_multiple_of(4096) || max_in_block < 4096 {
            return Err(ProtocolError::CdnHashMismatch {
                offset: cur,
                limit: remaining.min(i32::MAX as u64) as usize,
            });
        }
        let limit_u64 = if remaining >= 4096 {
            let mut cand = MAX_DOWNLOAD_CHUNK_SIZE as u64;
            while cand > 4096 && (cand > remaining || cand > max_in_block) {
                cand /= 2;
            }
            cand
        } else {
            4096
        };
        let limit_i32 = limit_u64 as i32;
        if validate_download_chunk(cur, limit_i32, false).is_err() {
            return Err(ProtocolError::CdnHashMismatch {
                offset: cur,
                limit: limit_i32 as usize,
            });
        }
        out.push((cur, limit_i32));
        cur = cur.checked_add(limit_u64).ok_or_else(|| {
            ProtocolError::InvalidChunkSpec("CDN fetch cursor overflow".to_string())
        })?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes_ctr_replaces_last_4_bytes_with_block_counter() {
        let key = [0x11u8; 32];
        let base_iv = [
            0xaa, 0xbb, 0xcc, 0xdd, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x99, 0x88,
            0x77, 0x66,
        ];
        let offset = 4096u64;
        let expected_block = (offset / 16) as u32;
        let mut expected_iv = base_iv;
        expected_iv[12..16].copy_from_slice(&expected_block.to_be_bytes());

        let plaintext = vec![0x5au8; 4096];
        let mut ciphertext = plaintext.clone();
        let mut enc = Aes256Ctr::new(&key.into(), &expected_iv.into());
        enc.apply_keystream(&mut ciphertext);

        let decrypted =
            decrypt_cdn_chunk(&key, &base_iv, offset, &ciphertext).expect("decrypt chunk");
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn verify_cdn_hashes_detects_single_bit_tamper() {
        let data = vec![0x33u8; 8192];
        let hash: [u8; 32] = Sha256::digest(&data).into();
        let entries = vec![FileHashEntry {
            offset: 0,
            limit: 8192,
            hash,
        }];
        assert!(verify_cdn_hashes(0, &data, &entries).is_ok());

        let mut tampered = data;
        tampered[4000] ^= 0x01;
        assert!(matches!(
            verify_cdn_hashes(0, &tampered, &entries),
            Err(ProtocolError::CdnHashMismatch {
                offset: 0,
                limit: 8192
            })
        ));
    }

    #[test]
    fn verify_cdn_hashes_rejects_sub_block_and_straddling_ranges() {
        let block0 = vec![0x11u8; 131_072];
        let block1 = vec![0x22u8; 131_072];
        let hashes_128k = vec![
            FileHashEntry {
                offset: 0,
                limit: 131_072,
                hash: Sha256::digest(&block0).into(),
            },
            FileHashEntry {
                offset: 131_072,
                limit: 131_072,
                hash: Sha256::digest(&block1).into(),
            },
        ];

        assert!(verify_cdn_hashes(0, &block0[..65_536], &hashes_128k).is_err());

        let mut corrupted_64k = block0[..65_536].to_vec();
        corrupted_64k[100] ^= 0xff;
        assert!(verify_cdn_hashes(0, &corrupted_64k, &hashes_128k).is_err());

        let mut corrupted_128k = Vec::with_capacity(131_072);
        corrupted_128k.extend_from_slice(&block0[65_536..]);
        corrupted_128k.extend_from_slice(&block1[..65_536]);
        corrupted_128k[10] ^= 0xff;
        assert!(verify_cdn_hashes(65_536, &corrupted_128k, &hashes_128k).is_err());
    }

    #[test]
    fn plan_cdn_fetch_subchunks_respects_512kib_and_1mib_bounds() {
        let subchunks = plan_cdn_fetch_subchunks(0, 655_360).expect("plan");
        assert_eq!(subchunks, vec![(0, 524_288), (524_288, 131_072)]);
        for (off, lim) in subchunks {
            assert!(validate_download_chunk(off, lim, false).is_ok());
        }

        let cross = plan_cdn_fetch_subchunks(917_504, 1_179_648).expect("cross");
        assert_eq!(cross, vec![(917_504, 131_072), (1_048_576, 131_072)]);
        for (off, lim) in cross {
            assert!(validate_download_chunk(off, lim, false).is_ok());
        }

        assert!(matches!(
            plan_cdn_fetch_subchunks(10_000, 20_000),
            Err(ProtocolError::CdnHashMismatch {
                offset: 10_000,
                limit: 10_000
            })
        ));
        assert!(plan_cdn_fetch_subchunks(1_044_480, 1_049_000).is_ok());
        assert!(matches!(
            plan_cdn_fetch_subchunks(1_046_000, 1_049_000),
            Err(ProtocolError::CdnHashMismatch {
                offset: 1_046_000,
                ..
            })
        ));
    }

    #[test]
    fn verify_cdn_hashes_rejects_empty_plaintext_when_covered_and_allows_past_eof() {
        let block0 = vec![0x11u8; 131_072];
        let block1 = vec![0x22u8; 131_072];
        let hash0 = FileHashEntry {
            offset: 0,
            limit: 131_072,
            hash: Sha256::digest(&block0).into(),
        };
        let hash1 = FileHashEntry {
            offset: 131_072,
            limit: 131_072,
            hash: Sha256::digest(&block1).into(),
        };
        let hashes_128k_0_only = vec![hash0.clone()];
        let hashes_128k = vec![hash0, hash1];

        assert!(matches!(
            verify_cdn_hashes(0, &[], &hashes_128k),
            Err(ProtocolError::CdnHashMismatch {
                offset: 0,
                limit: 131_072
            })
        ));
        assert!(matches!(
            verify_cdn_hashes(65_536, &[], &hashes_128k_0_only),
            Err(ProtocolError::CdnHashMismatch {
                offset: 65_536,
                limit: 131_072
            })
        ));

        assert!(verify_cdn_hashes(131_072, &[], &hashes_128k_0_only).is_ok());
        assert!(verify_cdn_hashes(262_144, &[], &hashes_128k).is_ok());
        assert!(verify_cdn_hashes(0, &[], &[]).is_ok());
    }
}
