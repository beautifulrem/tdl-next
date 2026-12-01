//! Finds the proxy the machine is already set up to use, so `--proxy` is only needed to
//! override it.
//!
//! Sources, first match wins: `ALL_PROXY`, `HTTPS_PROXY`, `HTTP_PROXY` (either case), then
//! the OS setting (Windows Internet Settings, macOS `scutil --proxy`, GNOME `gsettings`).
//! A candidate is used only if its port accepts a TCP connection, so a proxy app that was
//! closed without clearing the system setting does not break direct connections.

use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

/// A proxy found on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedProxy {
    /// Normalized URL (`http://host:port` or `socks5://host:port`). It keeps any
    /// `user:pass@`, so only its credential-free endpoint is ever shown.
    pub url: String,
    /// Where it came from, for display (`HTTPS_PROXY`, `Windows settings`, ...).
    pub source: &'static str,
}

static ACTIVE: OnceLock<DetectedProxy> = OnceLock::new();

/// The system proxy this process picked up, if any.
pub fn active() -> Option<&'static DetectedProxy> {
    ACTIVE.get()
}

pub(crate) fn remember(found: DetectedProxy) {
    let _ = ACTIVE.set(found);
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
    if get_env("NO_PROXY")
        .or_else(|| get_env("no_proxy"))
        .is_some_and(|v| v.trim() == "*")
    {
        return None;
    }
    let from_env = ENV_KEYS.iter().find_map(|key| {
        let url = normalize(&get_env(key)?)?;
        Some(DetectedProxy { url, source: key })
    });
    from_env
        .or_else(|| probe_os.then(os_proxy).flatten())
        .filter(|found| reachable(&found.url))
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
        "socks" | "socks4" | "socks4a" => "socks5".to_string(),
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

/// Whether the proxy's port takes a TCP connection within a short timeout.
fn reachable(url: &str) -> bool {
    let Some(authority) = url.split_once("://").map(|(_, rest)| rest) else {
        return false;
    };
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    let addrs: Vec<SocketAddr> = match host_port.to_socket_addrs() {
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
fn os_proxy() -> Option<DetectedProxy> {
    let out = command_output(
        "reg",
        &[
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
        ],
    )?;
    let url = parse_windows_reg(&out)?;
    Some(DetectedProxy {
        url,
        source: "Windows proxy settings",
    })
}

#[cfg(target_os = "macos")]
fn os_proxy() -> Option<DetectedProxy> {
    let out = command_output("scutil", &["--proxy"])?;
    let url = parse_scutil(&out)?;
    Some(DetectedProxy {
        url,
        source: "macOS proxy settings",
    })
}

#[cfg(all(unix, not(target_os = "macos")))]
fn os_proxy() -> Option<DetectedProxy> {
    let get = |key: &str| {
        command_output("gsettings", &["get", "org.gnome.system.proxy", key])
            .map(|v| v.trim().trim_matches('\'').to_string())
    };
    if get("mode")? != "manual" {
        return None;
    }
    let pick = |kind: &str, scheme: &str| {
        let host = command_output(
            "gsettings",
            &["get", &format!("org.gnome.system.proxy.{kind}"), "host"],
        )?;
        let host = host.trim().trim_matches('\'');
        let port = command_output(
            "gsettings",
            &["get", &format!("org.gnome.system.proxy.{kind}"), "port"],
        )?;
        let port: u16 = port.trim().parse().ok().filter(|p| *p > 0)?;
        (!host.is_empty()).then(|| format!("{scheme}://{host}:{port}"))
    };
    let url = pick("socks", "socks5")
        .or_else(|| pick("https", "http"))
        .or_else(|| pick("http", "http"))?;
    Some(DetectedProxy {
        url: normalize(&url)?,
        source: "GNOME proxy settings",
    })
}

#[cfg(not(any(windows, unix)))]
fn os_proxy() -> Option<DetectedProxy> {
    None
}

/// Reads `ProxyEnable` / `ProxyServer` from `reg query` output. `ProxyServer` is either
/// `host:port` or per-protocol `http=a:1;https=b:2;socks=c:3`.
#[cfg_attr(
    all(not(windows), not(test)),
    expect(dead_code, reason = "only the Windows backend calls it outside tests")
)]
fn parse_windows_reg(out: &str) -> Option<String> {
    let value = |name: &str| {
        out.lines().find_map(|line| {
            let mut parts = line.split_whitespace();
            (parts.next()? == name).then(|| {
                let _kind = parts.next();
                parts.collect::<Vec<_>>().join(" ")
            })
        })
    };
    let enabled = value("ProxyEnable")?;
    if enabled.trim() != "0x1" {
        return None;
    }
    let server = value("ProxyServer")?;
    if !server.contains('=') {
        return normalize(&server);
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
        return normalize(&format!("socks5://{addr}"));
    }
    find("https")
        .or_else(|| find("http"))
        .and_then(|addr| normalize(addr))
}

/// Reads the SOCKS, HTTPS or HTTP proxy (in that order) from `scutil --proxy` output.
#[cfg_attr(
    all(not(target_os = "macos"), not(test)),
    expect(dead_code, reason = "only the macOS backend calls it outside tests")
)]
fn parse_scutil(out: &str) -> Option<String> {
    let value = |key: &str| {
        out.lines().find_map(|line| {
            let (k, v) = line.split_once(':')?;
            (k.trim() == key).then(|| v.trim().to_string())
        })
    };
    for (prefix, scheme) in [("SOCKS", "socks5"), ("HTTPS", "http"), ("HTTP", "http")] {
        if value(&format!("{prefix}Enable")).as_deref() != Some("1") {
            continue;
        }
        let (Some(host), Some(port)) = (
            value(&format!("{prefix}Proxy")),
            value(&format!("{prefix}Port")),
        ) else {
            continue;
        };
        if let Some(url) = normalize(&format!("{scheme}://{host}:{port}")) {
            return Some(url);
        }
    }
    None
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
        assert_eq!(normalize("  "), None);
    }

    #[test]
    fn windows_registry_single_and_per_protocol() {
        let single =
            "\n    ProxyEnable    REG_DWORD    0x1\n    ProxyServer    REG_SZ    127.0.0.1:7890\n";
        assert_eq!(
            parse_windows_reg(single).as_deref(),
            Some("http://127.0.0.1:7890")
        );
        let split = "    ProxyEnable    REG_DWORD    0x1\n    ProxyServer    REG_SZ    http=127.0.0.1:7890;https=127.0.0.1:7890;socks=127.0.0.1:7891\n";
        assert_eq!(
            parse_windows_reg(split).as_deref(),
            Some("socks5://127.0.0.1:7891")
        );
        let off =
            "    ProxyEnable    REG_DWORD    0x0\n    ProxyServer    REG_SZ    127.0.0.1:7890\n";
        assert_eq!(parse_windows_reg(off), None);
    }

    #[test]
    fn scutil_prefers_socks_then_https() {
        let out = "<dictionary> {\n  HTTPEnable : 1\n  HTTPPort : 7890\n  HTTPProxy : 127.0.0.1\n  HTTPSEnable : 1\n  HTTPSPort : 7890\n  HTTPSProxy : 127.0.0.1\n  SOCKSEnable : 0\n}\n";
        assert_eq!(parse_scutil(out).as_deref(), Some("http://127.0.0.1:7890"));
        let socks = "  SOCKSEnable : 1\n  SOCKSPort : 7891\n  SOCKSProxy : 127.0.0.1\n";
        assert_eq!(
            parse_scutil(socks).as_deref(),
            Some("socks5://127.0.0.1:7891")
        );
        assert_eq!(parse_scutil("  HTTPEnable : 0\n"), None);
    }

    #[test]
    fn env_proxy_is_used_only_when_listening() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let env = HashMap::from([("https_proxy", format!("127.0.0.1:{port}"))]);
        let found = detect(|k| env.get(k).cloned(), false).expect("detected");
        assert_eq!(found.url, format!("http://127.0.0.1:{port}"));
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
}
