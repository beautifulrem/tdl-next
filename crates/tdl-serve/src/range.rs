/// Inclusive byte range `[start, end_inclusive]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end_inclusive: u64,
}

impl ByteRange {
    /// Returns the number of bytes covered by this inclusive range (`>= 1`).
    pub fn len(self) -> u64 {
        self.end_inclusive - self.start + 1
    }

    /// Always returns `false` since valid inclusive byte ranges span at least 1 byte.
    pub fn is_empty(self) -> bool {
        false
    }
}

/// Parsed outcome of an HTTP `Range` request against a resource of `total_size` bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RangeOutcome {
    /// Serve full representation (`200 OK`).
    Full { total_size: u64 },
    /// Serve single byte range (`206 Partial Content` with `Content-Range`).
    Single { range: ByteRange, total_size: u64 },
    /// Serve multiple byte ranges (`206 Partial Content` with `multipart/byteranges`).
    Multiple {
        ranges: Vec<ByteRange>,
        total_size: u64,
    },
    /// Reject with `416 Range Not Satisfiable` (`Content-Range: bytes */{total_size}`).
    Unsatisfiable { total_size: u64 },
}

const MIN_AMPLIFICATION_FLOOR_BYTES: u64 = 16 * 1024 * 1024;

/// Parses an RFC 9110 §14 `Range` header value against `total_size` and `max_ranges`.
pub fn parse_range_header(
    header_val: Option<&str>,
    total_size: u64,
    max_ranges: usize,
) -> RangeOutcome {
    let Some(raw) = header_val else {
        return RangeOutcome::Full { total_size };
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return RangeOutcome::Unsatisfiable { total_size };
    }

    let Some((unit, specs_raw)) = trimmed.split_once('=') else {
        return RangeOutcome::Unsatisfiable { total_size };
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        // Per RFC 9110 §14.1.2, ignore unknown range units and serve full representation.
        return RangeOutcome::Full { total_size };
    }

    if total_size == 0 {
        return RangeOutcome::Unsatisfiable { total_size: 0 };
    }

    let specs_trimmed = specs_raw.trim();
    if specs_trimmed.is_empty() {
        return RangeOutcome::Unsatisfiable { total_size };
    }

    let cap = max_ranges.max(1);
    let parts: Vec<&str> = specs_trimmed.split(',').take(cap + 1).collect();
    if parts.len() > cap {
        return RangeOutcome::Unsatisfiable { total_size };
    }

    let mut satisfiable = Vec::with_capacity(parts.len());
    for part in parts {
        let p = part.trim();
        let Some((start_s, end_s)) = p.split_once('-') else {
            return RangeOutcome::Unsatisfiable { total_size };
        };

        match (start_s.is_empty(), end_s.is_empty()) {
            (true, true) => {
                // `bytes=-` is malformed.
                return RangeOutcome::Unsatisfiable { total_size };
            }
            (true, false) => {
                // Suffix byte range: `bytes=-suffix`
                let Some(suffix_len) = parse_ascii_u64(end_s) else {
                    return RangeOutcome::Unsatisfiable { total_size };
                };
                if suffix_len == 0 {
                    return RangeOutcome::Unsatisfiable { total_size };
                }
                let take = suffix_len.min(total_size);
                let start = total_size - take;
                let end_inclusive = total_size - 1;
                satisfiable.push(ByteRange {
                    start,
                    end_inclusive,
                });
            }
            (false, true) => {
                // Open-ended byte range: `bytes=start-`
                let Some(start) = parse_ascii_u64(start_s) else {
                    return RangeOutcome::Unsatisfiable { total_size };
                };
                if start < total_size {
                    satisfiable.push(ByteRange {
                        start,
                        end_inclusive: total_size - 1,
                    });
                }
            }
            (false, false) => {
                // Closed-end byte range: `bytes=start-end`
                let Some(start) = parse_ascii_u64(start_s) else {
                    return RangeOutcome::Unsatisfiable { total_size };
                };
                let Some(end_raw) = parse_ascii_u64(end_s) else {
                    return RangeOutcome::Unsatisfiable { total_size };
                };
                if start > end_raw {
                    return RangeOutcome::Unsatisfiable { total_size };
                }
                if start < total_size {
                    let end_inclusive = end_raw.min(total_size - 1);
                    satisfiable.push(ByteRange {
                        start,
                        end_inclusive,
                    });
                }
            }
        }
    }

    match satisfiable.len() {
        0 => RangeOutcome::Unsatisfiable { total_size },
        1 => RangeOutcome::Single {
            range: satisfiable[0],
            total_size,
        },
        _ => {
            let total_requested = satisfiable
                .iter()
                .fold(0u64, |acc, r| acc.saturating_add(r.len()));
            let max_amplified = total_size
                .saturating_mul(2)
                .max(MIN_AMPLIFICATION_FLOOR_BYTES);
            if total_requested > max_amplified {
                return RangeOutcome::Unsatisfiable { total_size };
            }
            RangeOutcome::Multiple {
                ranges: satisfiable,
                total_size,
            }
        }
    }
}

fn parse_ascii_u64(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_excessive_comma_bomb_and_overlapping_amplification() {
        let comma_bomb = format!("bytes={}", "0-0,".repeat(100_000));
        assert_eq!(
            parse_range_header(Some(&comma_bomb), 1024, 16),
            RangeOutcome::Unsatisfiable { total_size: 1024 }
        );

        // 100 MiB file with 4 overlapping full-file ranges = 400 MiB > 200 MiB cap -> 416.
        let hundred_mib = 100 * 1024 * 1024;
        assert_eq!(
            parse_range_header(Some("bytes=0-,0-,0-,0-"), hundred_mib, 16),
            RangeOutcome::Unsatisfiable {
                total_size: hundred_mib
            }
        );

        // Non-amplifying multi-range still succeeds.
        assert!(matches!(
            parse_range_header(Some("bytes=0-1023,4096-8191"), hundred_mib, 16),
            RangeOutcome::Multiple { .. }
        ));
    }
}
