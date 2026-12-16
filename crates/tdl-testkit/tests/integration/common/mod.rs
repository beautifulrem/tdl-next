use std::io::{BufRead as _, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tdl_protocol::{BackendConfig, FileLocation, GrammersBackend, TdlSession};
use tdl_testkit::MockTelegramCluster;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

pub(crate) async fn connect(cluster: &MockTelegramCluster) -> GrammersBackend {
    GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
        .await
        .expect("connect to mock DC")
}

pub(crate) fn loc_file_ref(loc: &FileLocation) -> &[u8] {
    match loc {
        FileLocation::Document { file_reference, .. }
        | FileLocation::Photo { file_reference, .. } => file_reference,
        FileLocation::PeerPhoto { .. } => &[],
    }
}

pub(crate) struct MockDcChildGuard {
    child: Child,
    exited: bool,
    pub(crate) ready: Value,
}

impl MockDcChildGuard {
    pub(crate) async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        expected: u16,
    ) -> Value {
        let base_url = self.ready["control_url"].as_str().expect("control_url");
        let addr = base_url
            .strip_prefix("http://")
            .expect("http:// prefix in control_url");
        let raw = tokio::time::timeout(Duration::from_secs(10), async {
            let mut stream = TcpStream::connect(addr).await.expect("connect control_http");
        let body_str = body.map(Value::to_string).unwrap_or_default();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body_str}",
            body_str.len()
        );
        stream.write_all(req.as_bytes()).await.expect("write req");
        stream.flush().await.expect("flush req");

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.expect("read resp");
            raw
        }).await.unwrap_or_else(|_| panic!("timeout waiting for {method} {path}"));
        let text = String::from_utf8(raw).expect("utf8 http resp");
        let (head, resp_body) = text.split_once("\r\n\r\n").expect("http header separator");
        let status_line = head.lines().next().expect("status line");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("numeric status");
        assert_eq!(status, expected, "{method} {path}");
        serde_json::from_str(resp_body).expect("json body")
    }

    pub(crate) async fn post(&self, path: &str, body: Value) -> Value {
        self.request("POST", path, Some(&body), 200).await
    }

    pub(crate) async fn state(&self) -> Value {
        self.request("GET", "/v1/state", None, 200).await
    }

    pub(crate) async fn connect(&self, key: Option<[u8; 256]>) -> GrammersBackend {
        let ready = &self.ready;
        let dc = ready["dc1_endpoint"]
            .as_str()
            .expect("DC 1")
            .parse()
            .expect("dc1 addr");
        let session = TdlSession::new(1);
        session.clear_unauthed_default_endpoints();
        session.set_dc_endpoint(1, dc, key, false, false);
        GrammersBackend::connect(
            Arc::new(session),
            BackendConfig {
                endpoint_override: Some((1, dc)),
                test_dc_pubkey_pem: Some(ready["dc_pubkey_pem"].as_str().expect("dc key").into()),
                test_cdn_pubkey_pem: Some(
                    ready["cdn_pubkey_pem"].as_str().expect("cdn key").into(),
                ),
                ..BackendConfig::default()
            },
        )
        .await
        .expect("connect to tdl-mock-dc")
    }

    pub(crate) async fn shutdown_graceful(&mut self) {
        if self.exited {
            return;
        }
        #[cfg(unix)]
        {
            let pid = self.child.id().to_string();
            let kill_status = Command::new("kill")
                .args(["-TERM", &pid])
                .status()
                .expect("send SIGTERM");
            assert!(kill_status.success());
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(exit) = self.child.try_wait().expect("try_wait") {
                    self.exited = true;
                    assert!(exit.success(), "tdl-mock-dc exit status: {exit}");
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "tdl-mock-dc did not exit promptly after SIGTERM"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.exited = true;
        }
    }
}

impl Drop for MockDcChildGuard {
    fn drop(&mut self) {
        if !self.exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.exited = true;
        }
    }
}

pub(crate) async fn spawn_mock_dc_control() -> MockDcChildGuard {
    let bin_path = env!("CARGO_BIN_EXE_tdl-mock-dc");
    let child = Command::new(bin_path)
        .args(["--control-addr", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn tdl-mock-dc");
    let mut guard = MockDcChildGuard {
        child,
        exited: false,
        ready: Value::Null,
    };

    let stdout = guard.child.stdout.take().expect("child stdout");
    // Keep the guard outside the blocking read so a timeout terminates and reaps the child.
    let ready = tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        BufReader::new(stdout)
            .read_line(&mut line)
            .expect("read readiness line");
        serde_json::from_str(line.trim()).expect("valid readiness json")
    });
    guard.ready = tokio::time::timeout(Duration::from_secs(10), ready)
        .await
        .expect("mock DC startup timed out")
        .expect("readiness task");
    guard
}
