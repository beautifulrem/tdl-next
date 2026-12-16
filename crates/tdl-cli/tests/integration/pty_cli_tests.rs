use crate::common::login_mock_cluster;
#[cfg(unix)]
use crate::common::run_python_pty_script;

#[cfg(unix)]
#[test]
fn pty_split_stdout_json_stderr_inline_and_no_color_and_sigint_restore() {
    let tui_flag = if cfg!(feature = "tui") { "1" } else { "0" };
    run_python_pty_script("terminal.py", &[tui_flag]);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn split_stream_narrow_stderr_pty_clamps_width_and_rows() {
    use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster};

    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            2001,
            2001 * 17,
            "Narrow PTY Channel",
            Some("narrowpty"),
        ))
        .await;

    let mut urls = Vec::new();
    let payload = MockTelegramCluster::deterministic_bytes(128 * 1024, 42);
    for idx in 1..=16_i32 {
        let file_id = 90_000 + i64::from(idx);
        let _loc = cluster.seed_file(file_id, payload.clone()).await;
        cluster
            .seed_message(
                MockMessageSpec::new(2001, idx, format!("msg {idx}")).with_file(
                    file_id,
                    format!("日本語_file_{idx:02}_very_long_report_name.bin"),
                ),
            )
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

    let data_dir_str = data_dir.to_str().expect("utf8 data_dir");
    let out_dir_str = out_dir.to_str().expect("utf8 out_dir");
    let mut args = vec![data_dir_str, out_dir_str, &endpoint, dc_pem, cdn_pem];
    args.extend(urls.iter().map(String::as_str));
    run_python_pty_script("narrow.py", &args);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dl_partial_failure_json_jsonl_text_and_total_failure_exit_codes() {
    use std::process::Stdio;

    use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster};

    use crate::common::tdln_with_data;

    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            2001,
            2001 * 17,
            "Partial Fail Channel",
            Some("partialfail"),
        ))
        .await;

    let ok_payload = MockTelegramCluster::deterministic_bytes(64 * 1024, 0x77);
    cluster.seed_file(91_001, ok_payload.clone()).await;
    cluster
        .seed_message(MockMessageSpec::new(2001, 1, "valid").with_file(91_001, "ok.bin"))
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
        tdln_with_data(tmp.path(), &data_dir)
            .args(extra_args)
            .stdin(Stdio::null())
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
    run_python_pty_script("recover.py", &[]);
}
