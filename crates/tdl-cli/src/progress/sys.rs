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

#[cfg(target_os = "linux")]
pub(super) fn read_process_stats_line() -> Option<String> {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status")
        && let Some(bytes) = parse_proc_status_vm_rss_bytes(&status)
    {
        return Some(format!("RSS: {}", format_binary_bytes(bytes)));
    }
    if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
        let mut parts = statm.split_whitespace();
        let _total_pages = parts.next();
        if let Some(rss_pages_str) = parts.next()
            && let Ok(pages) = rss_pages_str.parse::<u64>()
        {
            let bytes = pages.saturating_mul(4096);
            return Some(format!("RSS: {}", format_binary_bytes(bytes)));
        }
    }
    None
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

    let env_cols = std::env::var("COLUMNS")
        .ok()
        .and_then(|v| v.trim().parse::<u16>().ok())
        .filter(|&v| v > 0);
    let env_rows = std::env::var("LINES")
        .ok()
        .and_then(|v| v.trim().parse::<u16>().ok())
        .filter(|&v| v > 0);
    if env_cols.is_some() || env_rows.is_some() {
        let fallback = crossterm::terminal::size().unwrap_or((80, 24));
        return (
            env_cols.unwrap_or(fallback.0).max(1),
            env_rows.unwrap_or(fallback.1).max(1),
        );
    }

    crossterm::terminal::size()
        .map(|(c, r)| (c.max(1), r.max(1)))
        .unwrap_or((80, 24))
}

#[cfg(test)]
mod tests {
    use super::*;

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
