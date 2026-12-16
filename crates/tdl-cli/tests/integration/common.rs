use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use tdl_testkit::MockTelegramCluster;

/// Proxy variables `tdln` reads when it looks for the machine's proxy.
const PROXY_VARS: [&str; 8] = [
    "ALL_PROXY",
    "all_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "NO_PROXY",
    "no_proxy",
];

/// Keeps the developer's environment out of `cmd`: drops every inherited `TDLN_*` variable
/// (`TDLN_PROXY`, `TDLN_POOL`, ...) and every proxy variable, sets `TDLN_DISABLE_KEYRING=1`
/// so nothing reaches the OS keychain, and `TDLN_NO_UPDATE_CHECK=1` so a run on a terminal
/// never asks GitHub for releases. Tests set what they need on top.
pub(crate) fn scrub_env(cmd: &mut Command) -> &mut Command {
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|k| k.starts_with("TDLN_")) {
            cmd.env_remove(key);
        }
    }
    for key in PROXY_VARS {
        cmd.env_remove(key);
    }
    cmd.env("TDLN_DISABLE_KEYRING", "1")
        .env("TDLN_NO_UPDATE_CHECK", "1")
}

/// The `tdln` binary under test, run with a [`scrub_env`] environment.
pub(crate) fn tdln_cmd() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tdln"));
    scrub_env(&mut cmd);
    cmd
}

/// Runs the binary with both the home and account storage scoped to the test.
pub(crate) fn tdln_with_data(home: &Path, data_dir: impl AsRef<Path>) -> Command {
    let mut cmd = tdln_cmd();
    cmd.env("HOME", home)
        .env("TDLN_DATA_DIR", data_dir.as_ref());
    cmd
}

/// Authenticates `tdln` against a local [`MockTelegramCluster`] using `login -T code`.
pub(crate) fn login_mock_cluster(cluster: &MockTelegramCluster, home: &Path, data_dir: &Path) {
    let endpoint = cluster.dc1_primary.addr.to_string();
    let dc_pem = cluster.dc_public_key_pem();
    let cdn_pem = cluster.cdn_public_key_pem();

    let mut login = tdln_with_data(home, data_dir)
        .args(["login", "-T", "code"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("TDLN_MTPROTO_ENDPOINT", &endpoint)
        .env("TDLN_TEST_DC_PUBKEY", dc_pem)
        .env("TDLN_TEST_CDN_PUBKEY", cdn_pem)
        .spawn()
        .expect("spawn tdl login");
    if let Some(mut stdin) = login.stdin.take() {
        stdin
            .write_all(b"+1234567890\n12345\n")
            .expect("write login code");
    }
    let login_out = login.wait_with_output().expect("wait login");
    assert!(
        login_out.status.success(),
        "login failed: status={} stderr={}",
        login_out.status,
        String::from_utf8_lossy(&login_out.stderr)
    );
}

/// Python drivers live in tests/pty so their fixtures and assertions can be checked directly.
#[cfg(unix)]
pub(crate) fn run_python_pty_script(name: &str, args: &[&str]) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/pty")
        .join(name);
    let status = scrub_env(&mut Command::new("python3"))
        .args(["-E", "-B"])
        .arg(path)
        .arg(env!("CARGO_BIN_EXE_tdln"))
        .args(args)
        .status()
        .unwrap_or_else(|e| panic!("spawn {name}: {e}"));
    assert!(status.success(), "{name} failed: {status}");
}
