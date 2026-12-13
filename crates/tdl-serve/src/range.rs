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

/// Parsed outcome of an HTTP `Range` request.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RangeOutcome {
    /// Serve full representation (`200 OK`).
    Full,
    /// Serve single byte range (`206 Partial Content` with `Content-Range`).
    Single(ByteRange),
    /// Serve multiple byte ranges (`206 Partial Content` with `multipart/byteranges`).
    Multiple(Vec<ByteRange>),
    /// Reject with `416 Range Not Satisfiable` (`Content-Range: bytes */{total_size}`).
    Unsatisfiable,
}

const MIN_AMPLIFICATION_FLOOR_BYTES: u64 = 16 * 1024 * 1024;
const MAX_EMPTY_RANGE_ELEMENTS: usize = 16;

/// Parses an RFC 9110 §14 `Range` header value against `total_size` and `max_ranges`.
pub(crate) fn parse_range_header(
    header_val: Option<&str>,
    total_size: u64,
    max_ranges: usize,
) -> RangeOutcome {
    let Some(raw) = header_val else {
        return RangeOutcome::Full;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return RangeOutcome::Unsatisfiable;
    }

    let Some((unit, specs_raw)) = trimmed.split_once('=') else {
        return RangeOutcome::Unsatisfiable;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        // Per RFC 9110 §14.1.2, ignore unknown range units and serve full representation.
        return RangeOutcome::Full;
    }

    if total_size == 0 {
        return RangeOutcome::Unsatisfiable;
    }

    let specs_trimmed = specs_raw.trim();
    if specs_trimmed.is_empty() {
        return RangeOutcome::Unsatisfiable;
    }

    let cap = max_ranges.max(1);
    let mut satisfiable = Vec::new();
    let mut empty = 0;
    let mut requested = 0;
    for part in specs_trimmed.split(',').map(str::trim) {
        // RFC 9110 section 5.6.1.2 excludes empty list elements from
        // the range count. Limit them separately to bound parsing work.
        if part.is_empty() {
            empty += 1;
            if empty > MAX_EMPTY_RANGE_ELEMENTS {
                return RangeOutcome::Unsatisfiable;
            }
            continue;
        }
        requested += 1;
        if requested > cap {
            return RangeOutcome::Unsatisfiable;
        }
        match parse_single_range_spec(part, total_size) {
            Err(()) => return RangeOutcome::Unsatisfiable,
            Ok(Some(range)) => satisfiable.push(range),
            Ok(None) => {}
        }
    }

    match satisfiable.len() {
        0 => RangeOutcome::Unsatisfiable,
        1 => RangeOutcome::Single(satisfiable[0]),
        _ => {
            let total_requested = satisfiable
                .iter()
                .fold(0u128, |acc, r| acc.saturating_add(u128::from(r.len())));
            let max_amplified = u128::from(total_size)
                .saturating_mul(2)
                .max(u128::from(MIN_AMPLIFICATION_FLOOR_BYTES));
            if total_requested > max_amplified {
                return RangeOutcome::Unsatisfiable;
            }
            RangeOutcome::Multiple(satisfiable)
        }
    }
}

/// Parses one comma-separated `Range` spec: returns `Err(())` if syntactically invalid,
/// `Ok(None)` if syntactically valid but unsatisfiable against `total_size`, or `Ok(Some(range))`.
fn parse_single_range_spec(spec: &str, total_size: u64) -> Result<Option<ByteRange>, ()> {
    let (start_s, end_s) = spec.split_once('-').ok_or(())?;
    match (start_s.is_empty(), end_s.is_empty()) {
        // `bytes=-` is malformed.
        (true, true) => Err(()),
        // Suffix byte range: `bytes=-suffix`
        (true, false) => {
            let suffix_len = parse_saturating_decimal(end_s).ok_or(())?;
            if suffix_len == 0 {
                return Ok(None);
            }
            let take = suffix_len.min(total_size);
            Ok(Some(ByteRange {
                start: total_size - take,
                end_inclusive: total_size - 1,
            }))
        }
        // Open-ended byte range: `bytes=start-`
        (false, true) => {
            let start = parse_saturating_decimal(start_s).ok_or(())?;
            Ok((start < total_size).then_some(ByteRange {
                start,
                end_inclusive: total_size - 1,
            }))
        }
        // Closed-end byte range: `bytes=start-end`
        (false, false) => {
            let start = parse_saturating_decimal(start_s).ok_or(())?;
            let end_raw = parse_saturating_decimal(end_s).ok_or(())?;
            // Saturated positions can still describe a reversed range, which
            // invalidates the whole list even when both lie past EOF.
            if decimal_key(start_s) > decimal_key(end_s) {
                return Err(());
            }
            Ok((start < total_size).then_some(ByteRange {
                start,
                end_inclusive: end_raw.min(total_size - 1),
            }))
        }
    }
}

fn decimal_key(digits: &str) -> (usize, &str) {
    let significant = digits.trim_start_matches('0');
    (significant.len(), significant)
}

fn parse_saturating_decimal(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // RFC 9110 permits arbitrarily long numerals. After digit validation
    // overflow is the only parse failure, and MAX is beyond every valid index.
    Some(s.parse::<u64>().unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn oversized_decimal_positions_are_compared_before_clamping() {
        for (spec, expected) in [
            ("7-18446744073709551616", "7-9"),
            ("-18446744073709551616", "0-9"),
            ("18446744073709551616-,2-4", "2-4"),
            ("18446744073709551616-018446744073709551617,2-4", "2-4"),
            ("0000000000000000000000007-00008", "7-8"),
        ] {
            assert_eq!(
                parse_range_header(Some(&format!("bytes={spec}")), 10, 2),
                parse_range_header(Some(&format!("bytes={expected}")), 10, 2),
                "{spec}",
            );
        }
        for spec in [
            "018446744073709551619-18446744073709551616,2-4",
            "18446744073709551616-18446744073709551615,2-4",
            "7-18446744073709551616x",
            "-+18446744073709551616",
        ] {
            assert_eq!(
                parse_range_header(Some(&format!("bytes={spec}")), 10, 2),
                RangeOutcome::Unsatisfiable,
                "{spec}",
            );
        }
    }

    #[test]
    fn empty_list_elements_do_not_count_as_requested_ranges() {
        let pair = parse_range_header(Some("bytes=0-1,5-6"), 10, 2);
        assert_eq!(parse_range_header(Some("bytes=, 0-1, ,5-6, "), 10, 2), pair,);
        assert_eq!(
            parse_range_header(Some("bytes=0-1,"), 10, 1),
            RangeOutcome::Single(ByteRange {
                start: 0,
                end_inclusive: 1
            }),
        );
        for bad in [
            "bytes=,,",
            "bytes=0-1,,2-3",
            "bytes=,0-1,bad",
            "bytes=11-,,0-1",
        ] {
            assert_eq!(
                parse_range_header(Some(bad), 10, 1),
                RangeOutcome::Unsatisfiable
            );
        }
        let excessive = format!("bytes={}0-1", ",".repeat(100_000));
        assert_eq!(
            parse_range_header(Some(&excessive), 10, 1),
            RangeOutcome::Unsatisfiable
        );
    }

    #[test]
    fn rejects_excessive_comma_bomb_and_overlapping_amplification() {
        let comma_bomb = format!("bytes={}", "0-0,".repeat(100_000));
        assert_eq!(
            parse_range_header(Some(&comma_bomb), 1024, 16),
            RangeOutcome::Unsatisfiable
        );

        // 100 MiB file with 4 overlapping full-file ranges = 400 MiB > 200 MiB cap -> 416.
        let hundred_mib = 100 * 1024 * 1024;
        assert_eq!(
            parse_range_header(Some("bytes=0-,0-,0-,0-"), hundred_mib, 16),
            RangeOutcome::Unsatisfiable
        );

        // Non-amplifying multi-range still succeeds.
        assert!(matches!(
            parse_range_header(Some("bytes=0-1023,4096-8191"), hundred_mib, 16),
            RangeOutcome::Multiple(_)
        ));

        // Huge total_size > u64::MAX / 2 must not saturate u64 amplification check.
        let huge = (u64::MAX / 2) + 1024;
        assert_eq!(
            parse_range_header(Some("bytes=0-,0-,0-"), huge, 16),
            RangeOutcome::Unsatisfiable
        );
    }

    #[test]
    fn range_parser_covers_all_rfc9110_forms_and_edge_cases() {
        // Zero-byte file
        assert_eq!(parse_range_header(None, 0, 16), RangeOutcome::Full);
        assert_eq!(
            parse_range_header(Some("bytes=0-0"), 0, 16),
            RangeOutcome::Unsatisfiable
        );
        assert_eq!(
            parse_range_header(Some("bytes=-1"), 0, 16),
            RangeOutcome::Unsatisfiable
        );

        // Unknown range unit ignored per RFC 9110
        assert_eq!(
            parse_range_header(Some("items=0-5"), 1000, 16),
            RangeOutcome::Full
        );

        // Single closed, clamped, open-ended, suffix
        assert_eq!(
            parse_range_header(Some("bytes=0-0"), 1000, 16),
            RangeOutcome::Single(ByteRange {
                start: 0,
                end_inclusive: 0
            })
        );
        assert_eq!(
            parse_range_header(Some("bytes=900-5000"), 1000, 16),
            RangeOutcome::Single(ByteRange {
                start: 900,
                end_inclusive: 999
            })
        );
        assert_eq!(
            parse_range_header(Some("bytes=900-"), 1000, 16),
            RangeOutcome::Single(ByteRange {
                start: 900,
                end_inclusive: 999
            })
        );
        assert_eq!(
            parse_range_header(Some("bytes=-64"), 1000, 16),
            RangeOutcome::Single(ByteRange {
                start: 936,
                end_inclusive: 999
            })
        );
        assert_eq!(
            parse_range_header(Some("bytes=-999999"), 1000, 16),
            RangeOutcome::Single(ByteRange {
                start: 0,
                end_inclusive: 999
            })
        );

        // Maximum permitted configured limit.
        assert_eq!(
            parse_range_header(Some("bytes=0-0"), 1000, usize::MAX),
            RangeOutcome::Single(ByteRange {
                start: 0,
                end_inclusive: 0
            })
        );

        // Multi-range and cap enforcement
        assert_eq!(
            parse_range_header(Some("bytes=0-3, 10-13"), 1000, 16),
            RangeOutcome::Multiple(vec![
                ByteRange {
                    start: 0,
                    end_inclusive: 3
                },
                ByteRange {
                    start: 10,
                    end_inclusive: 13
                },
            ])
        );
        assert_eq!(
            parse_range_header(Some("bytes=0-0, 1-1, 2-2"), 1000, 2),
            RangeOutcome::Unsatisfiable
        );

        // Multi-range where one range is unsatisfiable (-0 or past EOF) returns remaining satisfiable range.
        assert_eq!(
            parse_range_header(Some("bytes=-0, 0-10"), 1000, 16),
            RangeOutcome::Single(ByteRange {
                start: 0,
                end_inclusive: 10
            })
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
                RangeOutcome::Unsatisfiable,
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
                RangeOutcome::Full | RangeOutcome::Unsatisfiable => {}
                RangeOutcome::Single(range) => {
                    prop_assert!(total_size > 0);
                    prop_assert!(range.start <= range.end_inclusive);
                    prop_assert!(range.end_inclusive < total_size);
                    prop_assert!(range.len() >= 1);
                }
                RangeOutcome::Multiple(ranges) => {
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
