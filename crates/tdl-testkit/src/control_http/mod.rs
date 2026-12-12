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
                                    Ok::<_, std::convert::Infallible>(
                                        handle_http(req, cl_inner, nr_inner).await,
                                    )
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
) -> Response<Full<Bytes>> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    if path == "/v1/health" {
        if method != Method::GET {
            return method_not_allowed();
        }
        return json_resp(StatusCode::OK, &json!({ "ok": true }));
    }

    if path == "/v1/state" {
        if method != Method::GET {
            return method_not_allowed();
        }
        let snap = cluster.state_snapshot().await;
        return json_resp(StatusCode::OK, &snapshot_to_json(snap));
    }

    let body_bytes = match collect_bounded_body(req.into_body(), MAX_CONTROL_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(err) => return err.into_response(),
    };

    if method != Method::POST {
        return match path.as_str() {
            "/v1/reset"
            | "/v1/seed/user"
            | "/v1/seed/channel"
            | "/v1/seed/message"
            | "/v1/seed/messages"
            | "/v1/seed/file"
            | "/v1/seed/forum_topics"
            | "/v1/seed/participants"
            | "/v1/seed/blocked_peer"
            | "/v1/seed/auth_key"
            | "/v1/auth_config"
            | "/v1/faults/add"
            | "/v1/faults/clear"
            | "/v1/audit/clear"
            | "/v1/sent/clear"
            | "/v1/forwarded/clear"
            | "/v1/uploaded/clear"
            | "/v1/net/proxy"
            | "/v1/net/ntp"
            | "/v1/net/update" => method_not_allowed(),
            _ => not_found(),
        };
    }

    match path.as_str() {
        "/v1/reset" => handle_reset(&body_bytes, &cluster).await,
        "/v1/seed/user" => handle_seed_user(&body_bytes, &cluster).await,
        "/v1/seed/channel" => handle_seed_channel(&body_bytes, &cluster).await,
        "/v1/seed/message" => handle_seed_message(&body_bytes, &cluster).await,
        "/v1/seed/messages" => handle_seed_messages(&body_bytes, &cluster).await,
        "/v1/seed/file" => handle_seed_file(&body_bytes, &cluster).await,
        "/v1/seed/forum_topics" => handle_seed_forum_topics(&body_bytes, &cluster).await,
        "/v1/seed/participants" => handle_seed_participants(&body_bytes, &cluster).await,
        "/v1/seed/blocked_peer" => handle_seed_blocked_peer(&body_bytes, &cluster).await,
        "/v1/seed/auth_key" => handle_seed_auth_key(&body_bytes, &cluster).await,
        "/v1/auth_config" => handle_auth_config(&body_bytes, &cluster).await,
        "/v1/faults/add" => handle_faults_add(&body_bytes, &cluster).await,
        "/v1/faults/clear" => handle_faults_clear(&body_bytes, &cluster).await,
        "/v1/audit/clear" => {
            cluster.clear_audit_log().await;
            json_resp(StatusCode::OK, &json!({ "ok": true }))
        }
        "/v1/sent/clear" => handle_sent_clear(&body_bytes, &cluster).await,
        "/v1/forwarded/clear" => {
            cluster.clear_forwarded().await;
            json_resp(StatusCode::OK, &json!({ "ok": true }))
        }
        "/v1/uploaded/clear" => {
            cluster.clear_uploaded().await;
            json_resp(StatusCode::OK, &json!({ "ok": true }))
        }
        "/v1/net/proxy" => handle_net_proxy(&body_bytes, &net_registry).await,
        "/v1/net/ntp" => handle_net_ntp(&body_bytes, &net_registry).await,
        "/v1/net/update" => handle_net_update(&body_bytes, &net_registry).await,
        _ => not_found(),
    }
}

pub(super) fn parse_optional_json<T: for<'de> Deserialize<'de> + Default>(
    bytes: &[u8],
) -> Result<T, String> {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(T::default());
    }
    serde_json::from_slice(bytes).map_err(|e| format!("invalid JSON: {e}"))
}

pub(super) fn parse_json<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, String> {
    serde_json::from_slice(bytes).map_err(|e| format!("invalid JSON: {e}"))
}

pub(super) fn parse_json_value_or_empty_obj(bytes: &[u8]) -> Result<Value, String> {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    let val: Value = serde_json::from_slice(bytes).map_err(|e| format!("invalid JSON: {e}"))?;
    if !val.is_object() {
        return Err("expected JSON object".to_string());
    }
    Ok(val)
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

pub(super) fn json_resp(status: StatusCode, val: &Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(val.to_string())))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
}

pub(super) fn bad_request(msg: String) -> Response<Full<Bytes>> {
    json_resp(StatusCode::BAD_REQUEST, &json!({ "error": msg }))
}

#[derive(Debug)]
struct ControlBodyError {
    status: StatusCode,
    message: String,
}

impl ControlBodyError {
    fn into_response(self) -> Response<Full<Bytes>> {
        json_resp(self.status, &json!({ "error": self.message }))
    }
}

pub(super) fn not_found() -> Response<Full<Bytes>> {
    json_resp(StatusCode::NOT_FOUND, &json!({ "error": "not found" }))
}

async fn collect_bounded_body<B>(body: B, max_bytes: usize) -> Result<Bytes, ControlBodyError>
where
    B: hyper::body::Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    match Limited::new(body, max_bytes).collect().await {
        Ok(collected) => Ok(collected.to_bytes()),
        Err(e) if e.downcast_ref::<LengthLimitError>().is_some() => Err(ControlBodyError {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            message: format!("request body exceeds {max_bytes} bytes"),
        }),
        Err(e) => Err(ControlBodyError {
            status: StatusCode::BAD_REQUEST,
            message: format!("failed to read body: {e}"),
        }),
    }
}

pub(super) fn method_not_allowed() -> Response<Full<Bytes>> {
    json_resp(
        StatusCode::METHOD_NOT_ALLOWED,
        &json!({ "error": "method not allowed" }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_types_fit_within_clippy_result_large_err_budget() {
        assert!(std::mem::size_of::<ControlBodyError>() <= 32);
    }

    #[tokio::test]
    async fn bounded_body_rejects_oversized_payload_with_413() {
        let ok = collect_bounded_body(Full::new(Bytes::from_static(b"{}")), 16)
            .await
            .expect("within limit");
        assert_eq!(&ok[..], b"{}");

        let err_resp = collect_bounded_body(Full::new(Bytes::from(vec![b'x'; 32])), 16)
            .await
            .expect_err("exceeds limit")
            .into_response();
        assert_eq!(err_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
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
