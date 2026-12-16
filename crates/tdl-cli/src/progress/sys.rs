use std::io;

#[cfg(target_os = "linux")]
use tdl_core::format_binary_bytes;

#[cfg(any(target_os = "linux", test))]
fn parse_proc_status_vm_rss_bytes(status: &str) -> Option<u64> {
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let mut parts = rest.split_whitespace();
            let val = parts.next()?.parse::<u64>().ok()?;
            let unit = parts.next().unwrap_or("kB");
            let mult = match unit {
                "B" | "b" => 1,
                "kB" | "KB" => 1024,
                "mB" | "MB" => 1024 * 1024,
                "gB" | "GB" => 1024 * 1024 * 1024,
                _ => 1024,
            };
            return Some(val.saturating_mul(mult));
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn statm_resident_bytes(statm: &str, page_size: usize) -> Option<u64> {
    let pages = statm.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    Some(pages.saturating_mul(page_size as u64))
}

#[cfg(target_os = "linux")]
pub(super) fn read_process_stats_line() -> Option<String> {
    let bytes = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| parse_proc_status_vm_rss_bytes(&status))
        .or_else(|| {
            let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
            statm_resident_bytes(&statm, rustix::param::page_size())
        })?;
    Some(format!("RSS: {}", format_binary_bytes(bytes)))
}

#[cfg(not(target_os = "linux"))]
pub(super) const fn read_process_stats_line() -> Option<String> {
    None
}

/// Queries terminal dimensions from `stderr` first so split-stream invocations
/// (`stdout` piped via `--json`/`--jsonl`, `stderr` on a PTY) respect `stderr`'s PTY width/height.
pub(crate) fn stderr_terminal_size() -> (u16, u16) {
    if let Some((terminal_size::Width(cols), terminal_size::Height(rows))) =
        terminal_size::terminal_size_of(io::stderr())
    {
        return (cols.max(1), rows.max(1));
    }

    let fallback = crossterm::terminal::size().unwrap_or((80, 24));
    let dimension = |name, default| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.trim().parse::<u16>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(default)
            .max(1)
    };
    (
        dimension("COLUMNS", fallback.0),
        dimension("LINES", fallback.1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statm_uses_the_resident_column_and_host_page_size() {
        for page in [4096, 16_384, 65_536] {
            assert_eq!(
                statm_resident_bytes("17 3 2 0 0 0 0", page),
                Some(3 * page as u64)
            );
        }
        assert_eq!(statm_resident_bytes("17", 4096), None);
        assert_eq!(statm_resident_bytes("17 invalid", 4096), None);
    }

    #[test]
    fn parse_proc_status_vm_rss_handles_kb_missing_and_malformed() {
        let sample = "Name:\ttdl\nVmPeak:\t   65536 kB\nVmSize:\t   49152 kB\nVmRSS:\t   18432 kB\nThreads:\t8\n";
        assert_eq!(parse_proc_status_vm_rss_bytes(sample), Some(18432 * 1024));

        let sample_mb = "VmRSS:\t  4 mB\n";
        assert_eq!(
            parse_proc_status_vm_rss_bytes(sample_mb),
            Some(4 * 1024 * 1024)
        );

        assert_eq!(parse_proc_status_vm_rss_bytes("Name:\ttdl\n"), None);
        assert_eq!(
            parse_proc_status_vm_rss_bytes("VmRSS:\tnot_a_num kB\n"),
            None
        );
    }
}
