use std::io::{BufRead as _, BufReader};
use std::process::{Child, Command, Stdio};

use serde_json::Value;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

pub(crate) async fn http_request(
    base_url: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> (u16, Value) {
    let addr = base_url
        .strip_prefix("http://")
        .expect("http:// prefix in control_url");
    let mut stream = TcpStream::connect(addr)
        .await
        .expect("connect control_http");
    let body_str = body.map(Value::to_string).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body_str}",
        body_str.len()
    );
    stream.write_all(req.as_bytes()).await.expect("write req");
    stream.flush().await.expect("flush req");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read resp");
    let text = String::from_utf8(raw).expect("utf8 http resp");
    let (head, resp_body) = text.split_once("\r\n\r\n").expect("http header separator");
    let status_line = head.lines().next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let parsed: Value = serde_json::from_str(resp_body).expect("json body");
    (status, parsed)
}

pub(crate) struct MockDcChildGuard {
    child: Child,
    exited: bool,
}

impl MockDcChildGuard {
    pub(crate) async fn shutdown_graceful(&mut self) {
        if self.exited {
            return;
        }
        #[cfg(unix)]
        {
            use std::time::Duration;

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

pub(crate) fn spawn_mock_dc_control() -> (MockDcChildGuard, Value) {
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
    };

    let stdout = guard.child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(stdout);
    let mut first_line = String::new();
    reader
        .read_line(&mut first_line)
        .expect("read readiness line");
    let ready: Value = serde_json::from_str(first_line.trim()).expect("valid readiness json");
    (guard, ready)
}
