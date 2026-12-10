//! Finds the proxy the machine is already set up to use, so `--proxy` is only needed to
//! override it.
//!
//! Sources, first match wins: `ALL_PROXY`, `HTTPS_PROXY`, `HTTP_PROXY` (either case), then
//! the OS setting (Windows Internet Settings, macOS `scutil --proxy`, GNOME `gsettings`).
//! A candidate is used only if its port accepts a TCP connection, so a proxy app that was
//! closed without clearing the system setting does not break direct connections.

use std::fmt;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use zeroize::Zeroizing;

/// A proxy found on this machine.
#[derive(Clone, PartialEq, Eq)]
pub struct DetectedProxy {
    /// Normalized URL (`http://host:port` or `socks5://host:port`). It keeps any
    /// `user:pass@`, so only its credential-free endpoint is ever shown.
    pub url: Zeroizing<String>,
    /// Where it came from, for display (`HTTPS_PROXY`, `Windows settings`, ...).
    pub source: &'static str,
}

impl fmt::Debug for DetectedProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted = redact_endpoint(&self.url).unwrap_or_else(|| "[REDACTED]".to_string());
        f.debug_struct("DetectedProxy")
            .field("url", &redacted)
            .field("source", &self.source)
            .finish()
    }
}

static ACTIVE: Mutex<Option<DetectedProxy>> = Mutex::new(None);

/// The system proxy this process picked up (with any credentials stripped), if any.
pub fn active() -> Option<DetectedProxy> {
    ACTIVE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

pub(crate) fn clear() {
    *ACTIVE.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

pub(crate) fn remember(found: DetectedProxy) {
    *ACTIVE.lock().unwrap_or_else(PoisonError::into_inner) = Some(redact_detected(found));
}

fn redact_detected(mut found: DetectedProxy) -> DetectedProxy {
    found.url = Zeroizing::new(redact_endpoint(&found.url).unwrap_or_default());
    found
}

const ENV_KEYS: [&str; 6] = [
    "ALL_PROXY",
    "all_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
];

/// Looks for a usable proxy in `get_env`, then in the OS settings when `probe_os` is set.
pub fn detect<F>(get_env: F, probe_os: bool) -> Option<DetectedProxy>
where
    F: Fn(&str) -> Option<String>,
{
    let no_proxy = get_env("NO_PROXY")
        .filter(|v| !v.trim().is_empty())
        .or_else(|| get_env("no_proxy").filter(|v| !v.trim().is_empty()));
    // Target-aware bypass is not available in the MTProto transport. Fail closed for
    // automatic detection so a standard NO_PROXY list can never leak bypass targets to a proxy.
    if no_proxy.is_some_and(|v| v.split(',').any(|p| !p.trim().is_empty())) {
        return None;
    }
    for key in ENV_KEYS {
        let Some(raw) = get_env(key) else {
            continue;
        };
        let Some(url) = normalize(&raw) else {
            continue;
        };
        if reachable(&url) {
            return Some(DetectedProxy {
                url: Zeroizing::new(url),
                source: key,
            });
        }
    }
    if probe_os {
        for found in os_proxies() {
            if reachable(&found.url) {
                return Some(found);
            }
        }
    }
    None
}

/// Runs [`detect`] off the async worker pool so DNS/TCP/OS command probes never block Tokio.
pub(crate) async fn detect_process_async() -> Option<DetectedProxy> {
    tokio::task::spawn_blocking(|| detect(|k| std::env::var(k).ok(), true))
        .await
        .ok()
        .flatten()
}

/// Turns `host:port`, `http://host:port/`, `socks://host:port` and friends into a URL
/// [`tdl_protocol::ProxyConfig::from_url`] accepts; `None` for anything unusable.
pub fn normalize(raw: &str) -> Option<String> {
    let raw = raw.trim().trim_end_matches('/');
    if raw.is_empty() {
        return None;
    }
    let (scheme, rest) = match raw.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None => ("http".to_string(), raw),
    };
    let scheme = match scheme.as_str() {
        "http" | "https" | "socks5" | "socks5h" => scheme,
        "socks" => "socks5".to_string(),
        _ => return None,
    };
    let rest = rest.split('/').next().unwrap_or_default();
    if rest.is_empty() {
        return None;
    }
    let url = format!("{scheme}://{rest}");
    tdl_protocol::ProxyConfig::from_url(&url).ok()?;
    Some(url)
}

/// Formats a proxy URL as `scheme://host:port` (never credentials), or `None` when unset,
/// empty, direct, or unparsable.
pub(crate) fn redact_endpoint(raw: &str) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }
    let parsed = tdl_protocol::ProxyConfig::from_url(raw).ok()?;
    let (scheme, host, port) = match &parsed {
        tdl_protocol::ProxyConfig::Direct => return None,
        tdl_protocol::ProxyConfig::Socks5 {
            host,
            port,
            remote_dns,
            ..
        } => (
            if *remote_dns { "socks5h" } else { "socks5" },
            host.as_str(),
            *port,
        ),
        tdl_protocol::ProxyConfig::HttpConnect {
            host, port, tls, ..
        } => (if *tls { "https" } else { "http" }, host.as_str(), *port),
    };
    Some(format!("{scheme}://{}", format_host_port(host, port)))
}

/// Formats a host and port as `host:port`, bracketing bare IPv6 addresses.
pub(crate) fn format_host_port(host: &str, port: impl std::fmt::Display) -> String {
    if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn proxy_host_port(url: &str) -> Option<(String, u16)> {
    let parsed = tdl_protocol::ProxyConfig::from_url(url).ok()?;
    match &parsed {
        tdl_protocol::ProxyConfig::Socks5 { host, port, .. }
        | tdl_protocol::ProxyConfig::HttpConnect { host, port, .. } => Some((host.clone(), *port)),
        tdl_protocol::ProxyConfig::Direct => None,
    }
}

/// Whether the proxy's port takes a TCP connection within a short timeout.
fn reachable(url: &str) -> bool {
    let Some((host, port)) = proxy_host_port(url) else {
        return false;
    };
    let addrs: Vec<SocketAddr> = match (host.as_str(), port).to_socket_addrs() {
        Ok(addrs) => addrs.collect(),
        Err(_) => return false,
    };
    addrs
        .iter()
        .any(|addr| TcpStream::connect_timeout(addr, Duration::from_millis(400)).is_ok())
}

fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(windows)]
fn os_proxies() -> Vec<DetectedProxy> {
    let Some(out) = command_output(
        "reg",
        &[
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
        ],
    ) else {
        return Vec::new();
    };
    parse_windows_reg(&out)
        .into_iter()
        .map(|url| DetectedProxy {
            url: Zeroizing::new(url),
            source: "Windows proxy settings",
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn os_proxies() -> Vec<DetectedProxy> {
    let Some(out) = command_output("scutil", &["--proxy"]) else {
        return Vec::new();
    };
    parse_scutil(&out)
        .into_iter()
        .map(|url| DetectedProxy {
            url: Zeroizing::new(url),
            source: "macOS proxy settings",
        })
        .collect()
}

#[cfg(all(unix, not(target_os = "macos")))]
fn os_proxies() -> Vec<DetectedProxy> {
    let Some(out) = command_output("gsettings", &["list-recursively", "org.gnome.system.proxy"])
    else {
        return Vec::new();
    };
    parse_gsettings(&out)
        .into_iter()
        .map(|url| DetectedProxy {
            url: Zeroizing::new(url),
            source: "GNOME proxy settings",
        })
        .collect()
}

#[cfg(not(any(windows, unix)))]
fn os_proxies() -> Vec<DetectedProxy> {
    Vec::new()
}

fn push_unique_proxy(out: &mut Vec<String>, candidate: Option<String>) {
    if let Some(url) = candidate
        && !out.contains(&url)
    {
        out.push(url);
    }
}

/// Reads `ProxyEnable` / `ProxyServer` from `reg query` output in priority order
/// (`socks`, `https`, `http`). `ProxyServer` is either `host:port` or
/// per-protocol `http=a:1;https=b:2;socks=c:3`.
#[cfg_attr(
    all(not(windows), not(test)),
    expect(dead_code, reason = "only the Windows backend calls it outside tests")
)]
fn parse_windows_reg(out: &str) -> Vec<String> {
    let value = |name: &str| {
        out.lines().find_map(|line| {
            let mut parts = line.split_whitespace();
            (parts.next()? == name).then(|| {
                let _kind = parts.next();
                parts.collect::<Vec<_>>().join(" ")
            })
        })
    };
    let Some(enabled) = value("ProxyEnable") else {
        return Vec::new();
    };
    let enabled_num = enabled
        .trim()
        .strip_prefix("0x")
        .or_else(|| enabled.trim().strip_prefix("0X"))
        .map_or_else(
            || enabled.trim().parse::<u32>().ok(),
            |hex| u32::from_str_radix(hex, 16).ok(),
        );
    if enabled_num.unwrap_or(0) == 0 {
        return Vec::new();
    }
    let Some(server) = value("ProxyServer") else {
        return Vec::new();
    };
    let mut urls = Vec::new();
    if !server.contains('=') {
        push_unique_proxy(&mut urls, normalize(&server));
        return urls;
    }
    let entries: Vec<(String, String)> = server
        .split(';')
        .filter_map(|part| {
            let (kind, addr) = part.split_once('=')?;
            Some((kind.trim().to_ascii_lowercase(), addr.trim().to_string()))
        })
        .collect();
    let find = |kind: &str| entries.iter().find(|(k, _)| k == kind).map(|(_, a)| a);
    if let Some(addr) = find("socks") {
        let raw = if addr.contains("://") {
            addr.clone()
        } else {
            format!("socks5://{addr}")
        };
        push_unique_proxy(&mut urls, normalize(&raw));
    }
    for kind in ["https", "http"] {
        if let Some(addr) = find(kind) {
            push_unique_proxy(&mut urls, normalize(addr));
        }
    }
    urls
}

/// Reads SOCKS, HTTPS, and HTTP proxies (in priority order) from `scutil --proxy` output.
#[cfg_attr(
    all(not(target_os = "macos"), not(test)),
    expect(dead_code, reason = "only the macOS backend calls it outside tests")
)]
fn parse_scutil(out: &str) -> Vec<String> {
    let value = |key: &str| {
        out.lines().find_map(|line| {
            let (k, v) = line.split_once(':')?;
            (k.trim() == key).then(|| v.trim().to_string())
        })
    };
    let mut urls = Vec::new();
    for (prefix, scheme) in [("SOCKS", "socks5"), ("HTTPS", "http"), ("HTTP", "http")] {
        if value(&format!("{prefix}Enable")).as_deref() != Some("1") {
            continue;
        }
        let Some(host) = value(&format!("{prefix}Proxy")).filter(|h| !h.is_empty()) else {
            continue;
        };
        let Some(port) = value(&format!("{prefix}Port"))
            .and_then(|p| p.parse::<u16>().ok())
            .filter(|&p| p > 0)
        else {
            continue;
        };
        push_unique_proxy(
            &mut urls,
            normalize(&format!("{scheme}://{}", format_host_port(&host, port))),
        );
    }
    urls
}

/// Reads SOCKS, HTTPS, and HTTP proxies (in priority order) from
/// `gsettings list-recursively org.gnome.system.proxy`.
#[cfg_attr(
    all(any(not(unix), target_os = "macos"), not(test)),
    expect(
        dead_code,
        reason = "only the Linux/GNOME backend calls it outside tests"
    )
)]
fn parse_gsettings(out: &str) -> Vec<String> {
    let value = |schema: &str, key: &str| {
        out.lines().find_map(|line| {
            let mut parts = line.split_whitespace();
            let s = parts.next()?;
            let k = parts.next()?;
            (s == schema && k == key).then(|| {
                let rest = parts.collect::<Vec<_>>().join(" ");
                rest.trim().trim_matches('\'').to_string()
            })
        })
    };
    if value("org.gnome.system.proxy", "mode").as_deref() != Some("manual") {
        return Vec::new();
    }
    let mut urls = Vec::new();
    for (kind, scheme) in [("socks", "socks5"), ("https", "http"), ("http", "http")] {
        let schema = format!("org.gnome.system.proxy.{kind}");
        let Some(host) = value(&schema, "host").filter(|h| !h.is_empty()) else {
            continue;
        };
        let Some(port) = value(&schema, "port")
            .and_then(|p| p.parse::<u16>().ok())
            .filter(|&p| p > 0)
        else {
            continue;
        };
        push_unique_proxy(
            &mut urls,
            normalize(&format!("{scheme}://{}", format_host_port(&host, port))),
        );
    }
    urls
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn normalize_accepts_common_spellings() {
        assert_eq!(
            normalize("127.0.0.1:7890").as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            normalize("http://127.0.0.1:7890/").as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            normalize("socks://localhost:1080").as_deref(),
            Some("socks5://localhost:1080")
        );
        assert_eq!(
            normalize("SOCKS5H://u:p@h:1").as_deref(),
            Some("socks5h://u:p@h:1")
        );
        assert_eq!(normalize("pac://x"), None);
        assert_eq!(normalize("socks4://127.0.0.1:1080"), None);
        assert_eq!(normalize("socks4a://127.0.0.1:1080"), None);
        assert_eq!(normalize("127.0.0.1:0"), None);
        assert_eq!(normalize("socks5://127.0.0.1:0"), None);
        assert_eq!(normalize("  "), None);
    }

    #[test]
    fn proxy_host_port_applies_default_ports_for_portless_urls() {
        assert_eq!(
            proxy_host_port("http://proxy.example"),
            Some(("proxy.example".to_string(), 8080))
        );
        assert_eq!(
            proxy_host_port("http://proxy.example:80"),
            Some(("proxy.example".to_string(), 80))
        );
        assert_eq!(
            proxy_host_port("https://u:p@proxy.example"),
            Some(("proxy.example".to_string(), 443))
        );
        assert_eq!(
            proxy_host_port("socks5://127.0.0.1"),
            Some(("127.0.0.1".to_string(), 1080))
        );
        assert_eq!(
            proxy_host_port("socks5://[::1]:1081"),
            Some(("::1".to_string(), 1081))
        );
    }

    #[test]
    fn windows_registry_single_and_per_protocol() {
        let single =
            "\n    ProxyEnable    REG_DWORD    0x1\n    ProxyServer    REG_SZ    127.0.0.1:7890\n";
        assert_eq!(parse_windows_reg(single), vec!["http://127.0.0.1:7890"]);
        let split = "    ProxyEnable    REG_DWORD    0x00000001\n    ProxyServer    REG_SZ    http=127.0.0.1:7890;https=127.0.0.1:7890;socks=socks5://127.0.0.1:7891\n";
        assert_eq!(
            parse_windows_reg(split),
            vec!["socks5://127.0.0.1:7891", "http://127.0.0.1:7890"]
        );
        let off =
            "    ProxyEnable    REG_DWORD    0x0\n    ProxyServer    REG_SZ    127.0.0.1:7890\n";
        assert!(parse_windows_reg(off).is_empty());
    }

    #[test]
    fn scutil_prefers_socks_then_https_with_fallback_candidates() {
        let out = "<dictionary> {\n  HTTPEnable : 1\n  HTTPPort : 7890\n  HTTPProxy : 127.0.0.1\n  HTTPSEnable : 1\n  HTTPSPort : 7890\n  HTTPSProxy : 127.0.0.1\n  SOCKSEnable : 0\n}\n";
        assert_eq!(parse_scutil(out), vec!["http://127.0.0.1:7890"]);
        let socks = "  SOCKSEnable : 1\n  SOCKSPort : 7891\n  SOCKSProxy : ::1\n  HTTPEnable : 1\n  HTTPPort : 7890\n  HTTPProxy : 127.0.0.1\n";
        assert_eq!(
            parse_scutil(socks),
            vec!["socks5://[::1]:7891", "http://127.0.0.1:7890"]
        );
        assert!(parse_scutil("  HTTPEnable : 0\n").is_empty());
        assert!(
            parse_scutil("  HTTPEnable : 1\n  HTTPPort : 0\n  HTTPProxy : 127.0.0.1\n").is_empty()
        );
    }

    #[test]
    fn gsettings_parses_manual_proxies_and_skips_none_mode() {
        let manual = "\
org.gnome.system.proxy mode 'manual'
org.gnome.system.proxy.http host '127.0.0.1'
org.gnome.system.proxy.http port 7890
org.gnome.system.proxy.https host '127.0.0.1'
org.gnome.system.proxy.https port 7890
org.gnome.system.proxy.socks host '::1'
org.gnome.system.proxy.socks port 7891
";
        assert_eq!(
            parse_gsettings(manual),
            vec!["socks5://[::1]:7891", "http://127.0.0.1:7890"]
        );
        let disabled = "org.gnome.system.proxy mode 'none'\norg.gnome.system.proxy.http host '127.0.0.1'\norg.gnome.system.proxy.http port 7890\n";
        assert!(parse_gsettings(disabled).is_empty());
    }

    #[test]
    fn env_proxy_falls_back_across_unreachable_candidates() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let env = HashMap::from([
            ("ALL_PROXY", "127.0.0.1:1".to_string()),
            ("HTTPS_PROXY", format!("127.0.0.1:{port}")),
            ("NO_PROXY", "".to_string()),
            ("no_proxy", "".to_string()),
        ]);
        let found = detect(|k| env.get(k).cloned(), false).expect("fallback detected");
        assert_eq!(found.url.as_str(), format!("http://127.0.0.1:{port}"));
        assert_eq!(found.source, "HTTPS_PROXY");

        let blocked = HashMap::from([
            ("HTTPS_PROXY", format!("127.0.0.1:{port}")),
            ("NO_PROXY", "".to_string()),
            ("no_proxy", "localhost, *".to_string()),
        ]);
        assert_eq!(detect(|k| blocked.get(k).cloned(), false), None);
    }

    #[test]
    fn env_proxy_is_used_only_when_listening() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let env = HashMap::from([("https_proxy", format!("127.0.0.1:{port}"))]);
        let found = detect(|k| env.get(k).cloned(), false).expect("detected");
        assert_eq!(found.url.as_str(), format!("http://127.0.0.1:{port}"));
        assert_eq!(found.source, "https_proxy");
        drop(listener);

        // Nothing listens on the port any more: fall back to a direct connection.
        assert_eq!(detect(|k| env.get(k).cloned(), false), None);
    }

    #[test]
    fn no_proxy_star_disables_detection() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let env = HashMap::from([
            ("ALL_PROXY", format!("socks5://127.0.0.1:{port}")),
            ("NO_PROXY", "*".to_string()),
        ]);
        assert_eq!(detect(|k| env.get(k).cloned(), false), None);
    }

    #[test]
    fn no_proxy_entries_disable_automatic_detection() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        for value in ["localhost", "example.com, 127.0.0.1", "*"] {
            let env = HashMap::from([
                ("ALL_PROXY", format!("socks5://127.0.0.1:{port}")),
                ("NO_PROXY", value.to_string()),
            ]);
            assert_eq!(
                detect(|k| env.get(k).cloned(), false),
                None,
                "NO_PROXY={value} must disable automatic proxy detection"
            );
        }
    }

    #[test]
    fn redact_detected_strips_credentials_before_storing_active_proxy() {
        let raw = DetectedProxy {
            url: Zeroizing::new("socks5h://alice:s3cret@127.0.0.1:1080".to_string()),
            source: "ALL_PROXY",
        };
        let dbg = format!("{raw:?}");
        assert!(!dbg.contains("alice") && !dbg.contains("s3cret"), "{dbg}");
        let stored = redact_detected(raw);
        assert_eq!(stored.url.as_str(), "socks5h://127.0.0.1:1080");
        assert_eq!(stored.source, "ALL_PROXY");
        assert!(!stored.url.contains("alice"));
        assert!(!stored.url.contains("s3cret"));
    }
}
