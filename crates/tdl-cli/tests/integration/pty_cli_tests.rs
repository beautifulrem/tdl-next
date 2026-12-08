use crate::common::login_mock_cluster;
#[cfg(unix)]
use crate::common::run_python_pty_script;

#[cfg(unix)]
#[test]
fn pty_split_stdout_json_stderr_inline_and_no_color_and_sigint_restore() {
    let script = r#"
import signal

TDL = sys.argv[1]

def check_help_no_ansi(args, env_overrides, pop_keys=()):
    master_fd, slave_fd = open_sized_pty(24, 100)
    env = os.environ.copy()
    for k in pop_keys:
        env.pop(k, None)
    env.update(env_overrides)
    with tempfile.TemporaryDirectory() as home:
        env["HOME"] = home
        proc = None
        try:
            proc = subprocess.Popen(
                [TDL, *args],
                stdin=slave_fd,
                stdout=slave_fd,
                stderr=slave_fd,
                env=env,
                close_fds=True,
            )
            os.close(slave_fd)
            slave_fd = None
            out = drain_pty(master_fd, timeout=2.0)
            rc = proc.wait(timeout=5.0)
        finally:
            if slave_fd is not None:
                os.close(slave_fd)
            cleanup_pty_proc(proc, master_fd)
        assert rc == 0, f"{args} rc={rc}"
        assert b"\x1b[" not in out, f"ANSI leaked under {args}: {out!r}"

def check_tui_non_tty_error():
    with tempfile.TemporaryDirectory() as home:
        env = os.environ.copy()
        env["HOME"] = home
        res = subprocess.run(
            [TDL, "tui"],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            env=env,
            timeout=10.0,
        )
        assert res.returncode == 2, f"expected exit 2 for tui non-TTY, got {res.returncode}"
        assert res.stdout == b"", f"expected empty stdout, got {res.stdout!r}"
        assert b"\x1b[" not in res.stderr, f"ANSI leaked on non-TTY tui error: {res.stderr!r}"
        assert len(res.stderr.strip()) > 0

def check_termios_after_sigint_on_login_password():
    # Ensure raw mode / cursor / termios stays clean if SIGINT hits during prompt
    master_fd, slave_fd = open_sized_pty(24, 100)
    env = os.environ.copy()
    with tempfile.TemporaryDirectory() as home:
        env["HOME"] = home
        env["TDLN_DISABLE_KEYRING"] = "1"
        env["TDLN_NO_UPDATE_CHECK"] = "1"
        proc = None
        try:
            proc = subprocess.Popen(
                [TDL, "tui"],
                stdin=slave_fd,
                stdout=slave_fd,
                stderr=slave_fd,
                env=env,
                start_new_session=True,
                close_fds=True,
            )
            os.close(slave_fd)
            slave_fd = None
            # Drain PTY output until TUI enters alt-screen and renders initial frame
            buf = bytearray()
            t0 = time.monotonic()
            while time.monotonic() - t0 < 5.0:
                r, _, _ = select.select([master_fd], [], [], 0.05)
                if r:
                    chunk = os.read(master_fd, 65536)
                    if chunk:
                        buf.extend(chunk)
                        if b"Transfers" in buf:
                            break
            os.kill(proc.pid, signal.SIGINT)
            t1 = time.monotonic()
            while proc.poll() is None and time.monotonic() - t1 < 5.0:
                r, _, _ = select.select([master_fd], [], [], 0.05)
                if r:
                    try:
                        os.read(master_fd, 65536)
                    except OSError:
                        break
            rc = proc.wait(timeout=5.0)
            assert_termios_restored(master_fd, check_opost=True)
        finally:
            if slave_fd is not None:
                os.close(slave_fd)
            cleanup_pty_proc(proc, master_fd)
        assert rc == 130, f"expected 130 after SIGINT in TUI, got {rc}"

check_help_no_ansi(
    ["--help"],
    {"NO_COLOR": "1", "CLICOLOR_FORCE": "1", "FORCE_COLOR": "1", "TERM": "xterm-256color"},
)
check_help_no_ansi(
    ["--no-color", "--help"],
    {"TERM": "xterm-256color"},
    pop_keys=("NO_COLOR",),
)
if sys.argv[2] == "1":
    check_tui_non_tty_error()
    check_termios_after_sigint_on_login_password()
"#;

    let tui_flag = if cfg!(feature = "tui") { "1" } else { "0" };
    run_python_pty_script(script, &[tui_flag], "PTY CLI tests");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn split_stream_narrow_stderr_pty_clamps_width_and_rows() {
    use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster};

    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 2001 * 17,
            title: "Narrow PTY Channel".to_string(),
            username: Some("narrowpty".to_string()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let mut urls = Vec::new();
    let payload = MockTelegramCluster::deterministic_bytes(128 * 1024, 42);
    for idx in 1..=16_i32 {
        let file_id = 90_000 + i64::from(idx);
        let _loc = cluster.seed_file(file_id, payload.clone()).await;
        cluster
            .seed_message(MockMessageSpec {
                id: idx,
                peer_id: 2001,
                grouped_id: None,
                text: format!("msg {idx}"),
                file_id,
                file_name: format!("日本語_file_{idx:02}_very_long_report_name.bin"),
                dc_id: 1,
            })
            .await;
        urls.push(format!("https://t.me/c/2001/{idx}"));
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let out_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&data_dir).expect("create state dir");
    std::fs::create_dir_all(&out_dir).expect("create out dir");

    login_mock_cluster(&cluster, tmp.path(), &data_dir);

    let endpoint = cluster.dc1_primary.addr.to_string();
    let dc_pem = cluster.dc_public_key_pem();
    let cdn_pem = cluster.cdn_public_key_pem();

    // Run `tdl dl` in split-stream configuration: stdin=DEVNULL, stdout=PIPE (--json), stderr=PTY (30x12)
    let py_script = r#"
import json
import re
import unicodedata

TDL = sys.argv[1]
DATA_DIR = sys.argv[2]
OUT_DIR = sys.argv[3]
ENDPOINT = sys.argv[4]
DC_PEM = sys.argv[5]
CDN_PEM = sys.argv[6]
URLS = sys.argv[7:]

def display_width(s):
    w = 0
    for ch in s:
        if unicodedata.combining(ch):
            continue
        ea = unicodedata.east_asian_width(ch)
        w += 2 if ea in ("W", "F") else 1
    return w

master_fd, slave_fd = open_sized_pty(12, 30)

env = os.environ.copy()
env["TDLN_DATA_DIR"] = DATA_DIR
env["TDLN_DISABLE_KEYRING"] = "1"
env["TDLN_NO_UPDATE_CHECK"] = "1"
env["TDLN_MTPROTO_ENDPOINT"] = ENDPOINT
env["TDLN_TEST_DC_PUBKEY"] = DC_PEM
env["TDLN_TEST_CDN_PUBKEY"] = CDN_PEM
env["TDLN_LIMIT"] = "8"
env["TDLN_SIZE"] = "131072"
env["TERM"] = "xterm-256color"

cmd = [TDL, "dl", "-d", OUT_DIR, "--template", "{{ .FileName }}", "--json"]
for u in URLS:
    cmd.extend(["-u", u])

proc = None
try:
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=slave_fd,
        env=env,
        close_fds=True,
    )
    os.close(slave_fd)
    slave_fd = None

    stderr_raw = drain_pty(master_fd, timeout=10.0, proc=proc, chunk_size=65536)
    stdout_bytes, _ = proc.communicate(timeout=15.0)
finally:
    if slave_fd is not None:
        os.close(slave_fd)
    cleanup_pty_proc(proc, master_fd)

assert proc.returncode == 0, f"dl failed rc={proc.returncode} stderr={stderr_raw!r}"
assert b"\x1b[" not in stdout_bytes, f"ANSI leaked onto stdout: {stdout_bytes!r}"
parsed = json.loads(stdout_bytes.decode("utf-8"))
assert len(parsed["completed"]) == len(URLS), f"expected {len(URLS)} downloads, got {parsed}"

# Verify stderr PTY received inline progress and never exceeded 30 cols or 8 rows
text = stderr_raw.decode("utf-8", errors="replace")
assert "\x1b[?25l" in text and "\x1b[?25h" in text, f"missing cursor hide/show in {text!r}"
assert "\x1b[6n" not in stdout_bytes.decode("utf-8", errors="replace")

# Strip non-layout ANSI sequences and split on cursor-up redraws/newlines to check every rendered line
clean_frames = re.split(r"\x1b\[\d+A\r?", text)
ansi_re = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
# Finished files scroll up above the live rows; the live viewport starts at the header.
header_re = re.compile(r"^\S \d+/\d+")
for frame in clean_frames:
    lines = [ansi_re.sub("", l).replace("\r", "") for l in frame.split("\n")]
    non_empty = [l for l in lines if l]
    live = next((non_empty[i:] for i, l in enumerate(non_empty) if header_re.match(l)), non_empty)
    assert len(live) <= 8, f"frame exceeded 8 rows ({len(live)}): {live!r}"
    for l in non_empty:
        w = display_width(l)
        assert w <= 30, f"line width {w} > 30: {l!r}"
"#;

    let data_dir_str = data_dir.to_str().expect("utf8 data_dir");
    let out_dir_str = out_dir.to_str().expect("utf8 out_dir");
    let mut args = vec![data_dir_str, out_dir_str, &endpoint, dc_pem, cdn_pem];
    args.extend(urls.iter().map(String::as_str));
    run_python_pty_script(py_script, &args, "split-stream narrow PTY test");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dl_partial_failure_json_jsonl_text_and_total_failure_exit_codes() {
    use std::process::Stdio;

    use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster};

    use crate::common::tdln_cmd;

    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 2001 * 17,
            title: "Partial Fail Channel".to_string(),
            username: Some("partialfail".to_string()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let ok_payload = MockTelegramCluster::deterministic_bytes(64 * 1024, 0x77);
    cluster.seed_file(91_001, ok_payload.clone()).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 1,
            peer_id: 2001,
            grouped_id: None,
            text: "valid".to_string(),
            file_id: 91_001,
            file_name: "ok.bin".to_string(),
            dc_id: 1,
        })
        .await;
    cluster
        .seed_message(MockMessageSpec {
            id: 2,
            peer_id: 2001,
            grouped_id: None,
            text: "broken".to_string(),
            file_id: 999_999, // unseeded -> LOCATION_INVALID
            file_name: "broken.bin".to_string(),
            dc_id: 1,
        })
        .await;

    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let out_json_dir = tmp.path().join("dl_json");
    let out_jsonl_dir = tmp.path().join("dl_jsonl");
    let out_text_dir = tmp.path().join("dl_text");
    let out_total_dir = tmp.path().join("dl_total");
    std::fs::create_dir_all(&data_dir).expect("mkdir state");

    login_mock_cluster(&cluster, tmp.path(), &data_dir);

    let endpoint = cluster.dc1_primary.addr.to_string();
    let dc_pem = cluster.dc_public_key_pem();
    let cdn_pem = cluster.cdn_public_key_pem();

    let run_dl = |extra_args: &[&str]| {
        tdln_cmd()
            .args(extra_args)
            .stdin(Stdio::null())
            .env("HOME", tmp.path())
            .env("TDLN_DATA_DIR", &data_dir)
            .env("TDLN_MTPROTO_ENDPOINT", &endpoint)
            .env("TDLN_TEST_DC_PUBKEY", dc_pem)
            .env("TDLN_TEST_CDN_PUBKEY", cdn_pem)
            .env("NO_COLOR", "1")
            .output()
            .expect("run tdl dl")
    };

    // 1. Mixed partial batch with --json: exits 1, emits DlSummaryJson with completed + failed
    let res_json = run_dl(&[
        "dl",
        "-u",
        "https://t.me/c/2001/1",
        "-u",
        "https://t.me/c/2001/2",
        "-d",
        out_json_dir.to_str().expect("utf8 path"),
        "--json",
    ]);
    assert_eq!(
        res_json.status.code(),
        Some(1),
        "expected exit 1 on partial dl --json, stderr={}",
        String::from_utf8_lossy(&res_json.stderr)
    );
    let json_val: serde_json::Value =
        serde_json::from_slice(&res_json.stdout).expect("valid DlSummaryJson on stdout");
    assert_eq!(json_val["completed"].as_array().map(Vec::len), Some(1));
    assert_eq!(json_val["failed"].as_array().map(Vec::len), Some(1));
    assert_eq!(json_val["failed"][0]["source"], "2001/2");
    assert_eq!(
        std::fs::read(out_json_dir.join("2001_1_ok.bin")).expect("read ok.bin"),
        ok_payload
    );
    assert!(!out_json_dir.join("2001_2_broken.bin").exists());

    // 2. Mixed partial batch with --jsonl: exits 1, emits DlItemJson then DlSummaryJson
    let res_jsonl = run_dl(&[
        "dl",
        "-u",
        "https://t.me/c/2001/1",
        "-u",
        "https://t.me/c/2001/2",
        "-d",
        out_jsonl_dir.to_str().expect("utf8 path"),
        "--jsonl",
    ]);
    assert_eq!(res_jsonl.status.code(), Some(1));
    let jsonl_str = String::from_utf8(res_jsonl.stdout).expect("utf8 jsonl");
    let jsonl_lines: Vec<&str> = jsonl_str.lines().collect();
    assert_eq!(jsonl_lines.len(), 2);
    let summary_val: serde_json::Value =
        serde_json::from_str(jsonl_lines[1]).expect("valid jsonl summary");
    assert_eq!(summary_val["completed"].as_array().map(Vec::len), Some(1));
    assert_eq!(summary_val["failed"].as_array().map(Vec::len), Some(1));
    assert_eq!(summary_val["failed"][0]["source"], "2001/2");

    // 3. Mixed partial batch in human/text mode: exits 1, summarizes failure on stderr
    let res_text = run_dl(&[
        "dl",
        "-u",
        "https://t.me/c/2001/1",
        "-u",
        "https://t.me/c/2001/2",
        "-d",
        out_text_dir.to_str().expect("utf8 path"),
    ]);
    assert_eq!(res_text.status.code(), Some(1));
    let stdout_text = String::from_utf8_lossy(&res_text.stdout);
    let stderr_text = String::from_utf8_lossy(&res_text.stderr);
    assert!(
        stdout_text.contains("Downloaded 1 file") && stdout_text.contains("1 failed"),
        "unexpected stdout: {stdout_text}"
    );
    assert!(
        stderr_text.contains("1 download failed") && stderr_text.contains("2001/2"),
        "unexpected stderr: {stderr_text}"
    );

    // 4. Total/single failure with --json: preserves typed EngineError exit code (6 = Integrity/NotFound)
    let res_total = run_dl(&[
        "dl",
        "-u",
        "https://t.me/c/2001/2",
        "-d",
        out_total_dir.to_str().expect("utf8 path"),
        "--json",
    ]);
    assert_eq!(
        res_total.status.code(),
        Some(6),
        "expected typed NotFound exit code 6 on total failure, got {:?} stderr={}",
        res_total.status.code(),
        String::from_utf8_lossy(&res_total.stderr)
    );
    assert!(
        res_total.stdout.is_empty(),
        "total failure should not emit DlSummaryJson: {}",
        String::from_utf8_lossy(&res_total.stdout)
    );
    assert!(String::from_utf8_lossy(&res_total.stderr).contains("error:"));
}

#[cfg(unix)]
#[test]
fn pty_recover_encrypted_backup_prompts_interactively_without_passphrase_flag() {
    let py_script = r#"
TDL = sys.argv[1]

with tempfile.TemporaryDirectory() as root:
    src_data = os.path.join(root, "src_data")
    dst_data = os.path.join(root, "dst_data")
    enc_file = os.path.join(root, "vault.backup.tdln.enc")
    env = os.environ.copy()
    env["HOME"] = root
    env["TDLN_DISABLE_KEYRING"] = "1"
    env["TDLN_NO_UPDATE_CHECK"] = "1"
    env["NO_COLOR"] = "1"
    env.pop("TDLN_BACKUP_PASSPHRASE", None)

    # Create an encrypted backup non-interactively
    env_src = env.copy()
    env_src["TDLN_DATA_DIR"] = src_data
    res_bk = subprocess.run(
        [TDL, "backup", "-d", enc_file, "--passphrase", "s3cr3t-pass"],
        capture_output=True,
        env=env_src,
        timeout=15.0,
    )
    assert res_bk.returncode == 0, f"backup failed: {res_bk.stderr!r}"

    # Recover interactively over PTY WITHOUT --passphrase flag
    master_fd, slave_fd = open_sized_pty(24, 100)
    env_dst = env.copy()
    env_dst["TDLN_DATA_DIR"] = dst_data

    proc = None
    try:
        proc = subprocess.Popen(
            [TDL, "recover", "-f", enc_file, "--json"],
            stdin=slave_fd,
            stdout=subprocess.PIPE,
            stderr=slave_fd,
            env=env_dst,
            close_fds=True,
        )
        os.close(slave_fd)
        slave_fd = None

        buf = bytearray()
        t0 = time.monotonic()
        prompted = False
        while time.monotonic() - t0 < 15.0:
            r, _, _ = select.select([master_fd], [], [], 0.1)
            if r:
                try:
                    chunk = os.read(master_fd, 4096)
                except OSError:
                    break
                if not chunk:
                    break
                buf.extend(chunk)
                if not prompted and b"passphrase" in buf.lower():
                    os.write(master_fd, b"s3cr3t-pass\r")
                    prompted = True
            if proc.poll() is not None and prompted:
                break

        stdout_b, _ = proc.communicate(timeout=10.0)
        assert_termios_restored(master_fd)
    finally:
        if slave_fd is not None:
            os.close(slave_fd)
        cleanup_pty_proc(proc, master_fd)

    assert prompted, f"recover did not prompt for passphrase on PTY: {buf!r}"
    assert proc.returncode == 0, f"recover failed rc={proc.returncode} stderr={buf!r}"
    assert b"s3cr3t-pass" not in buf, f"passphrase echoed onto PTY: {buf!r}"
"#;

    run_python_pty_script(py_script, &[], "pty recover prompt test");
}
