mod fault_handlers;
mod net_handlers;
mod seed_handlers;
mod snapshot_json;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full, LengthLimitError, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use crate::mock_dc::MockTelegramCluster;

use fault_handlers::{handle_faults_add, handle_faults_clear, handle_sent_clear};
use net_handlers::{NetServerRegistry, handle_net_ntp, handle_net_proxy, handle_net_update};
use seed_handlers::{
    handle_auth_config, handle_reset, handle_seed_auth_key, handle_seed_blocked_peer,
    handle_seed_channel, handle_seed_file, handle_seed_forum_topics, handle_seed_message,
    handle_seed_messages, handle_seed_participants, handle_seed_user,
};
use snapshot_json::snapshot_to_json;

/// Maximum accepted HTTP JSON body size on the loopback control plane (64 MiB).
pub const MAX_CONTROL_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Startup readiness payload printed as single-line JSON by `tdl-mock-dc`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlStartupInfo {
    pub control_url: String,
    pub dc1_endpoint: String,
    pub dc_pubkey_pem: String,
    pub cdn_pubkey_pem: String,
    pub dc_ports: HashMap<String, u16>,
}

/// Loopback HTTP/1.1 + JSON control plane server wrapping a [`MockTelegramCluster`].
pub struct ControlServer {
    addr: SocketAddr,
    cluster: Arc<MockTelegramCluster>,
    net_registry: Arc<NetServerRegistry>,
    shutdown_tx: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for ControlServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlServer")
            .field("addr", &self.addr)
            .finish()
    }
}

impl ControlServer {
    /// Binds and starts the HTTP/JSON control server on `addr` (`127.0.0.1:0` supported).
    pub async fn start(
        addr: SocketAddr,
        cluster: Arc<MockTelegramCluster>,
    ) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind(addr).await?;
        let local_addr = listener.local_addr()?;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let cluster_clone = Arc::clone(&cluster);
        let net_registry = Arc::new(NetServerRegistry::default());
        let net_clone = Arc::clone(&net_registry);

        let task = tokio::spawn(async move {
            let mut rx_accept = shutdown_rx.clone();
            let mut conn_tasks = JoinSet::new();
            loop {
                tokio::select! {
                    _ = rx_accept.changed() => {
                        break;
                    }
                    Some(_) = conn_tasks.join_next(), if !conn_tasks.is_empty() => {}
                    accepted = listener.accept() => {
                        let Ok((stream, _peer)) = accepted else {
                            break;
                        };
                        let cl = Arc::clone(&cluster_clone);
                        let nr = Arc::clone(&net_clone);
                        let mut rx_conn = shutdown_rx.clone();
                        conn_tasks.spawn(async move {
                            let svc = service_fn(move |req: Request<Incoming>| {
                                let cl_inner = Arc::clone(&cl);
                                let nr_inner = Arc::clone(&nr);
                                async move {
                                    let reply = handle_http(req, cl_inner, nr_inner).await;
                                    Ok::<_, std::convert::Infallible>(json_resp(reply))
                                }
                            });
                            let io = TokioIo::new(stream);
                            tokio::select! {
                                _ = rx_conn.changed() => {}
                                _ = http1::Builder::new().serve_connection(io, svc) => {}
                            }
                        });
                    }
                }
            }
            drop(listener);
            conn_tasks.abort_all();
            while conn_tasks.join_next().await.is_some() {}
        });

        Ok(Self {
            addr: local_addr,
            cluster,
            net_registry,
            shutdown_tx,
            task: Some(task),
        })
    }

    pub fn control_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn startup_info(&self) -> ControlStartupInfo {
        ControlStartupInfo {
            control_url: self.control_url(),
            dc1_endpoint: self.cluster.dc1_primary.addr.to_string(),
            dc_pubkey_pem: self.cluster.dc_public_key_pem().to_string(),
            cdn_pubkey_pem: self.cluster.cdn_public_key_pem().to_string(),
            dc_ports: self.cluster.dc_ports(),
        }
    }

    /// Stops accepting new control connections, cancels active keep-alive handlers, and clears
    /// auxiliary net servers only after all connection handlers have exited.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        self.net_registry.clear_all().await;
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn handle_http(
    req: Request<Incoming>,
    cluster: Arc<MockTelegramCluster>,
    net_registry: Arc<NetServerRegistry>,
) -> ControlResult {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path();
    match path {
        "/v1/health" | "/v1/state" if parts.method != Method::GET => {
            return Err(ControlError::MethodNotAllowed);
        }
        "/v1/health" => return Ok(json!({ "ok": true })),
        "/v1/state" => return Ok(snapshot_to_json(cluster.state_snapshot().await)),
        _ => {}
    }

    let bytes = collect_bounded_body(body, MAX_CONTROL_BODY_BYTES).await?;
    // Check the method only for a known route. Unknown paths always return 404.
    let post_body = (parts.method == Method::POST)
        .then_some(bytes)
        .ok_or(ControlError::MethodNotAllowed);
    match path {
        "/v1/reset" => handle_reset(&post_body?, &cluster).await,
        "/v1/seed/user" => handle_seed_user(&post_body?, &cluster).await,
        "/v1/seed/channel" => handle_seed_channel(&post_body?, &cluster).await,
        "/v1/seed/message" => handle_seed_message(&post_body?, &cluster).await,
        "/v1/seed/messages" => handle_seed_messages(&post_body?, &cluster).await,
        "/v1/seed/file" => handle_seed_file(&post_body?, &cluster).await,
        "/v1/seed/forum_topics" => handle_seed_forum_topics(&post_body?, &cluster).await,
        "/v1/seed/participants" => handle_seed_participants(&post_body?, &cluster).await,
        "/v1/seed/blocked_peer" => handle_seed_blocked_peer(&post_body?, &cluster).await,
        "/v1/seed/auth_key" => handle_seed_auth_key(&post_body?, &cluster).await,
        "/v1/auth_config" => handle_auth_config(&post_body?, &cluster).await,
        "/v1/faults/add" => handle_faults_add(&post_body?, &cluster).await,
        "/v1/faults/clear" => handle_faults_clear(&post_body?, &cluster).await,
        "/v1/audit/clear" => {
            post_body?;
            cluster.clear_audit_log().await;
            Ok(json!({ "ok": true }))
        }
        "/v1/sent/clear" => handle_sent_clear(&post_body?, &cluster).await,
        "/v1/forwarded/clear" => {
            post_body?;
            cluster.clear_forwarded().await;
            Ok(json!({ "ok": true }))
        }
        "/v1/uploaded/clear" => {
            post_body?;
            cluster.clear_uploaded().await;
            Ok(json!({ "ok": true }))
        }
        "/v1/net/proxy" => handle_net_proxy(&post_body?, &net_registry).await,
        "/v1/net/ntp" => handle_net_ntp(&post_body?, &net_registry).await,
        "/v1/net/update" => handle_net_update(&post_body?, &net_registry).await,
        _ => Err(ControlError::NotFound),
    }
}

pub(super) fn parse_optional_json<T: for<'de> Deserialize<'de> + Default>(
    bytes: &[u8],
) -> Result<T, String> {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(T::default());
    }
    parse_json(bytes)
}

pub(super) fn parse_json<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, String> {
    serde_json::from_slice(bytes).map_err(|e| format!("invalid JSON: {e}"))
}

pub(super) fn parse_json_object(bytes: &[u8]) -> Result<serde_json::Map<String, Value>, String> {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(serde_json::Map::new());
    }
    match parse_json(bytes)? {
        Value::Object(map) => Ok(map),
        _ => Err("expected JSON object".into()),
    }
}

pub(super) fn decode_fixed_bytes<const N: usize>(
    b64: &str,
    field: &str,
) -> Result<[u8; N], String> {
    let raw = STANDARD
        .decode(b64)
        .map_err(|e| format!("invalid {field}: {e}"))?;
    let arr: [u8; N] = raw
        .try_into()
        .map_err(|v: Vec<u8>| format!("{field} must be {N} bytes, got {}", v.len()))?;
    Ok(arr)
}

type ControlResult = Result<Value, ControlError>;

#[derive(Debug)]
enum ControlError {
    BadRequest(String),
    MethodNotAllowed,
    NotFound,
    PayloadTooLarge(usize),
}

impl From<String> for ControlError {
    fn from(message: String) -> Self {
        Self::BadRequest(message)
    }
}

fn json_resp(reply: ControlResult) -> Response<Full<Bytes>> {
    let (status, body) = match reply {
        Ok(value) => (StatusCode::OK, value),
        Err(ControlError::BadRequest(message)) => {
            (StatusCode::BAD_REQUEST, json!({ "error": message }))
        }
        Err(ControlError::MethodNotAllowed) => (
            StatusCode::METHOD_NOT_ALLOWED,
            json!({ "error": "method not allowed" }),
        ),
        Err(ControlError::NotFound) => (StatusCode::NOT_FOUND, json!({ "error": "not found" })),
        Err(ControlError::PayloadTooLarge(limit)) => (
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "error": format!("request body exceeds {limit} bytes") }),
        ),
    };
    let mut response = Response::new(Full::new(Bytes::from(body.to_string())));
    *response.status_mut() = status;
    response.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    response
}

async fn collect_bounded_body<B>(body: B, max_bytes: usize) -> Result<Bytes, ControlError>
where
    B: hyper::body::Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    match Limited::new(body, max_bytes).collect().await {
        Ok(collected) => Ok(collected.to_bytes()),
        Err(e) if e.downcast_ref::<LengthLimitError>().is_some() => {
            Err(ControlError::PayloadTooLarge(max_bytes))
        }
        Err(e) => Err(ControlError::BadRequest(format!(
            "failed to read body: {e}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_types_fit_within_clippy_result_large_err_budget() {
        assert!(std::mem::size_of::<ControlError>() <= 32);
    }

    #[tokio::test]
    async fn bounded_body_rejects_oversized_payload_with_413() {
        let ok = collect_bounded_body(Full::new(Bytes::from_static(b"{}")), 16)
            .await
            .expect("within limit");
        assert_eq!(&ok[..], b"{}");

        let err = collect_bounded_body(Full::new(Bytes::from(vec![b'x'; 32])), 16)
            .await
            .expect_err("exceeds limit");
        assert_eq!(json_resp(Err(err)).status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn shutdown_cancels_keep_alive_connections_and_releases_cluster_refs() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        let cluster = Arc::new(MockTelegramCluster::start().await);
        let server = ControlServer::start(
            "127.0.0.1:0".parse().expect("loopback addr"),
            Arc::clone(&cluster),
        )
        .await
        .expect("start control server");
        let addr = server.addr;

        // Open an HTTP/1.1 keep-alive connection and leave it idle after /v1/health.
        let mut conn = TcpStream::connect(addr).await.expect("connect");
        conn.write_all(
            b"GET /v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n",
        )
        .await
        .expect("write request");
        let mut buf = [0u8; 512];
        let n = conn.read(&mut buf).await.expect("read health response");
        assert!(
            std::str::from_utf8(&buf[..n])
                .unwrap_or("")
                .starts_with("HTTP/1.1 200 OK")
        );

        server.shutdown().await;
        assert_eq!(
            Arc::strong_count(&cluster),
            1,
            "shutdown must cancel and drain keep-alive handlers holding cluster refs"
        );
        let eof = tokio::time::timeout(std::time::Duration::from_secs(2), conn.read(&mut buf))
            .await
            .expect("keep-alive socket should close promptly on shutdown")
            .expect("read after shutdown");
        assert_eq!(
            eof, 0,
            "expected EOF on keep-alive connection after shutdown"
        );
    }
}
