//! Go-style duration parsing (`5m`, `1h30m`, `200ms`, `1.5s`).

use std::time::Duration;

use crate::error::CoreError;

/// Parses a non-negative Go-style duration string (`"0"`, `"5m"`, `"1h30m"`, `"200ms"`, `"1.5s"`).
pub fn parse_go_duration(raw: &str) -> Result<Duration, CoreError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(CoreError::InvalidConfig(
            "empty duration string".to_string(),
        ));
    }
    let s = if let Some(rest) = s.strip_prefix('+') {
        rest
    } else if s.starts_with('-') {
        return Err(CoreError::InvalidConfig(format!(
            "duration cannot be negative: '{raw}'"
        )));
    } else {
        s
    };

    if s == "0" {
        return Ok(Duration::ZERO);
    }

    let mut total_ns: u128 = 0;
    let mut rest = s;
    let mut parsed_any = false;

    while !rest.is_empty() {
        // Parse integer or decimal magnitude
        let num_end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .ok_or_else(|| CoreError::InvalidConfig(format!("missing unit in duration '{raw}'")))?;
        if num_end == 0 {
            return Err(CoreError::InvalidConfig(format!(
                "invalid duration syntax '{raw}'"
            )));
        }
        let num_str = &rest[..num_end];
        if num_str == "." || num_str.bytes().filter(|&b| b == b'.').count() > 1 {
            return Err(CoreError::InvalidConfig(format!(
                "invalid numeric magnitude '{num_str}' in duration '{raw}'"
            )));
        }
        rest = &rest[num_end..];

        let unit_end = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let unit = &rest[..unit_end];
        rest = &rest[unit_end..];

        let unit_ns: u128 = match unit {
            "ns" => 1,
            "us" | "µs" | "μs" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60 * 1_000_000_000,
            "h" => 3_600 * 1_000_000_000,
            _ => {
                return Err(CoreError::InvalidConfig(format!(
                    "unknown unit '{unit}' in duration '{raw}'"
                )));
            }
        };

        let seg_ns = scale_decimal_ns(num_str, unit_ns)
            .ok_or_else(|| CoreError::InvalidConfig(format!("duration overflow in '{raw}'")))?;
        total_ns = total_ns
            .checked_add(seg_ns)
            .ok_or_else(|| CoreError::InvalidConfig(format!("duration overflow in '{raw}'")))?;
        parsed_any = true;
    }

    if !parsed_any {
        return Err(CoreError::InvalidConfig(format!(
            "invalid duration '{raw}'"
        )));
    }

    let secs = u64::try_from(total_ns / 1_000_000_000)
        .map_err(|_| CoreError::InvalidConfig(format!("duration too large: '{raw}'")))?;
    let nanos = (total_ns % 1_000_000_000) as u32;
    Ok(Duration::new(secs, nanos))
}

fn scale_decimal_ns(num_str: &str, unit_ns: u128) -> Option<u128> {
    if let Some((int_part, frac_part)) = num_str.split_once('.') {
        let whole: u128 = if int_part.is_empty() {
            0
        } else {
            int_part.parse().ok()?
        };
        let mut frac_ns: u128 = 0;
        let mut scale = unit_ns;
        for b in frac_part.bytes() {
            let digit = (b - b'0') as u128;
            if scale >= 10 {
                scale /= 10;
                frac_ns = frac_ns.checked_add(digit.checked_mul(scale)?)?;
            } else {
                break;
            }
        }
        whole.checked_mul(unit_ns)?.checked_add(frac_ns)
    } else {
        let whole: u128 = num_str.parse().ok()?;
        whole.checked_mul(unit_ns)
    }
}
