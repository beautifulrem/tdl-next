use std::io::{BufRead as _, BufReader};
use std::process::{Child, Command, Stdio};

use serde_json::Value;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

pub async fn http_request(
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

pub fn spawn_mock_dc_control() -> (Child, Value) {
    let bin_path = env!("CARGO_BIN_EXE_tdl-mock-dc");
    let mut child = Command::new(bin_path)
        .args(["--control-addr", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tdl-mock-dc");

    let stdout = child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(stdout);
    let mut first_line = String::new();
    reader
        .read_line(&mut first_line)
        .expect("read readiness line");
    let ready: Value = serde_json::from_str(first_line.trim()).expect("valid readiness json");
    (child, ready)
}
