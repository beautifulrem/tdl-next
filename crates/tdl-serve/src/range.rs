/// Inclusive byte range `[start, end_inclusive]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ByteRange {
    pub start: u64,
    pub end_inclusive: u64,
}

impl ByteRange {
    /// Returns the number of bytes covered by this inclusive range (`>= 1`).
    pub(crate) fn len(self) -> u64 {
        self.end_inclusive - self.start + 1
    }
}

/// Parsed outcome of an HTTP `Range` request against a resource of `total_size` bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RangeOutcome {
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
pub(crate) fn parse_range_header(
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
    use proptest::prelude::*;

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

    #[test]
    fn range_parser_covers_all_rfc9110_forms_and_edge_cases() {
        // Zero-byte file
        assert_eq!(
            parse_range_header(None, 0, 16),
            RangeOutcome::Full { total_size: 0 }
        );
        assert_eq!(
            parse_range_header(Some("bytes=0-0"), 0, 16),
            RangeOutcome::Unsatisfiable { total_size: 0 }
        );
        assert_eq!(
            parse_range_header(Some("bytes=-1"), 0, 16),
            RangeOutcome::Unsatisfiable { total_size: 0 }
        );

        // Unknown range unit ignored per RFC 9110
        assert_eq!(
            parse_range_header(Some("items=0-5"), 1000, 16),
            RangeOutcome::Full { total_size: 1000 }
        );

        // Single closed, clamped, open-ended, suffix
        assert_eq!(
            parse_range_header(Some("bytes=0-0"), 1000, 16),
            RangeOutcome::Single {
                range: ByteRange {
                    start: 0,
                    end_inclusive: 0
                },
                total_size: 1000
            }
        );
        assert_eq!(
            parse_range_header(Some("bytes=900-5000"), 1000, 16),
            RangeOutcome::Single {
                range: ByteRange {
                    start: 900,
                    end_inclusive: 999
                },
                total_size: 1000
            }
        );
        assert_eq!(
            parse_range_header(Some("bytes=900-"), 1000, 16),
            RangeOutcome::Single {
                range: ByteRange {
                    start: 900,
                    end_inclusive: 999
                },
                total_size: 1000
            }
        );
        assert_eq!(
            parse_range_header(Some("bytes=-64"), 1000, 16),
            RangeOutcome::Single {
                range: ByteRange {
                    start: 936,
                    end_inclusive: 999
                },
                total_size: 1000
            }
        );
        assert_eq!(
            parse_range_header(Some("bytes=-999999"), 1000, 16),
            RangeOutcome::Single {
                range: ByteRange {
                    start: 0,
                    end_inclusive: 999
                },
                total_size: 1000
            }
        );

        // Multi-range and cap enforcement
        assert_eq!(
            parse_range_header(Some("bytes=0-3, 10-13"), 1000, 16),
            RangeOutcome::Multiple {
                ranges: vec![
                    ByteRange {
                        start: 0,
                        end_inclusive: 3
                    },
                    ByteRange {
                        start: 10,
                        end_inclusive: 13
                    },
                ],
                total_size: 1000
            }
        );
        assert_eq!(
            parse_range_header(Some("bytes=0-0, 1-1, 2-2"), 1000, 2),
            RangeOutcome::Unsatisfiable { total_size: 1000 }
        );

        // Unsatisfiable and malformed
        for bad in [
            "bytes=1000-",
            "bytes=99999-100000",
            "bytes=-0",
            "bytes=10-5",
            "bytes=abc-def",
            "bytes=-",
            "bytes=",
            "malformed",
        ] {
            assert_eq!(
                parse_range_header(Some(bad), 1000, 16),
                RangeOutcome::Unsatisfiable { total_size: 1000 },
                "expected Unsatisfiable for {bad:?}"
            );
        }
    }

    proptest! {
        #[test]
        fn prop_parse_range_header_never_panics_and_preserves_bounds(
            total_size in 0u64..10_000_000,
            range_hdr in prop_oneof![
                Just(None),
                ".*".prop_map(Some),
                (0u64..12_000_000, 0u64..12_000_000).prop_map(|(a, b)| Some(format!("bytes={a}-{b}"))),
                (0u64..12_000_000).prop_map(|a| Some(format!("bytes={a}-"))),
                (0u64..12_000_000).prop_map(|s| Some(format!("bytes=-{s}"))),
                (0u64..1000, 0u64..1000, 1000u64..2000).prop_map(|(a, b, c)| Some(format!("bytes={a}-{b}, {c}-"))),
            ],
        ) {
            let out = parse_range_header(range_hdr.as_deref(), total_size, 16);
            match out {
                RangeOutcome::Full { total_size: t } | RangeOutcome::Unsatisfiable { total_size: t } => {
                    prop_assert_eq!(t, total_size);
                }
                RangeOutcome::Single { range, total_size: t } => {
                    prop_assert_eq!(t, total_size);
                    prop_assert!(total_size > 0);
                    prop_assert!(range.start <= range.end_inclusive);
                    prop_assert!(range.end_inclusive < total_size);
                    prop_assert!(range.len() >= 1);
                }
                RangeOutcome::Multiple { ranges, total_size: t } => {
                    prop_assert_eq!(t, total_size);
                    prop_assert!(total_size > 0);
                    prop_assert!(ranges.len() >= 2 && ranges.len() <= 16);
                    for r in ranges {
                        prop_assert!(r.start <= r.end_inclusive);
                        prop_assert!(r.end_inclusive < total_size);
                    }
                }
            }
        }
    }
}
