use std::sync::Arc;
use std::time::Duration;

use grammers_mtproto::transport;
use grammers_mtsender::{
    ConnectionParams, InvocationError, NoRetries, SenderPool, SenderPoolHandle,
};
use grammers_tl_types as tl;
use tokio::sync::{RwLock, RwLockWriteGuard};
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use super::BackendConfig;
use crate::error::ProtocolError;
use crate::proxy::{LoopbackSocksBridge, ProxyConfig};
use crate::session::TdlSession;
use crate::timeout::with_timeout;

/// Invokes `request` on a raw `SenderPoolHandle` with an optional timeout, returning both
/// the invocation result and whether the local timeout fired (without sending a
/// generation-blind `disconnect_from_dc` that could abort concurrent or newly opened
/// connections).
pub(crate) async fn invoke_sender_raw_with_timeout<R: tl::RemoteCall>(
    handle: &SenderPoolHandle,
    dc_id: i32,
    request: &R,
    timeout: Option<Duration>,
) -> (Result<R::Return, InvocationError>, bool) {
    let mut timed_out = false;
    let fut = handle.invoke_in_dc(dc_id, request);
    let timed_out_ref = &mut timed_out;
    let res = crate::net_status::track(dc_id, async move {
        with_timeout(timeout, fut).await.unwrap_or_else(|dur| {
            *timed_out_ref = true;
            Err(InvocationError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("MTProto RPC to DC {dc_id} timed out after {dur:?}"),
            )))
        })
    })
    .await;
    (res, timed_out)
}

pub(crate) async fn invoke_dc_raw_with_timeout<R: tl::RemoteCall>(
    handle: &MainHandle,
    dc_id: i32,
    request: &R,
    timeout: Option<Duration>,
) -> Result<R::Return, InvocationError> {
    let (sender, generation) = handle.snapshot().await;
    let (res, timed_out) = invoke_sender_raw_with_timeout(&sender, dc_id, request, timeout).await;
    if timed_out {
        handle.recycle_if_generation(generation).await;
    }
    res
}

pub(crate) async fn invoke_dc_with_timeout<R: tl::RemoteCall>(
    handle: &MainHandle,
    dc_id: i32,
    request: &R,
    timeout: Option<Duration>,
) -> Result<R::Return, ProtocolError> {
    invoke_dc_raw_with_timeout(handle, dc_id, request, timeout)
        .await
        .map_err(ProtocolError::from_invocation_error)
}

pub(crate) fn tag_flood_dc(err: ProtocolError, dc_id: i32) -> ProtocolError {
    match err {
        ProtocolError::FloodWait { seconds, premium } => ProtocolError::DcFloodWait {
            dc_id,
            seconds,
            premium,
        },
        other => other,
    }
}

pub(crate) struct MainConnection {
    pub(super) handle: SenderPoolHandle,
    generation: u64,
    shut_down: bool,
    _bridge: Option<LoopbackSocksBridge>,
    runner_task: JoinHandle<()>,
    updates_task: JoinHandle<()>,
}

impl MainConnection {
    pub(super) fn replace(&mut self, mut next: MainConnection) -> Option<MainConnection> {
        if self.shut_down {
            next.shutdown();
            return None;
        }
        next.generation = self.generation.wrapping_add(1);
        next.shut_down = false;
        Some(std::mem::replace(self, next))
    }

    fn recycle_sender_pool(&mut self, session: &Arc<TdlSession>, config: &BackendConfig) {
        self.handle.quit();
        self.runner_task.abort();
        self.updates_task.abort();
        let proxy_url = self._bridge.as_ref().map(LoopbackSocksBridge::socks5_url);
        let adapter = Arc::new(session.adapter());
        let (handle, runner_task, updates_task) = spawn_sender_pool(
            adapter,
            config,
            config.use_ipv6,
            proxy_url.as_deref().map(String::as_str),
        );
        self.handle = handle;
        self.runner_task = runner_task;
        self.updates_task = updates_task;
        self.generation = self.generation.wrapping_add(1);
    }

    pub(super) fn shutdown(&mut self) {
        self.shut_down = true;
        self.generation = self.generation.wrapping_add(1);
        self.handle.quit();
        self.runner_task.abort();
        self.updates_task.abort();
        self._bridge.take();
    }
}

impl Drop for MainConnection {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Shared, generation-tracked handle to the main MTProto `SenderPool`.
///
/// Recycling on local timeout aborts any wedged `create_connection` / half-open socket
/// once per generation without disturbing newly created connections or racing `shutdown`.
#[derive(Clone)]
pub(crate) struct MainHandle {
    inner: Arc<RwLock<MainConnection>>,
    session: Arc<TdlSession>,
    config: BackendConfig,
}

impl MainHandle {
    pub(crate) fn new(
        conn: MainConnection,
        session: Arc<TdlSession>,
        config: BackendConfig,
    ) -> Self {
        Self {
            inner: Arc::new(RwLock::new(conn)),
            session,
            config,
        }
    }

    async fn snapshot(&self) -> (SenderPoolHandle, u64) {
        let guard = self.inner.read().await;
        (guard.handle.clone(), guard.generation)
    }

    async fn recycle_if_generation(&self, observed_generation: u64) {
        let mut guard = self.inner.write().await;
        if guard.shut_down || guard.generation != observed_generation {
            return;
        }
        guard.recycle_sender_pool(&self.session, &self.config);
    }

    pub(crate) async fn disconnect_from_dc(&self, dc_id: i32) {
        let _ = self.inner.read().await.handle.disconnect_from_dc(dc_id);
    }

    pub(super) async fn write(&self) -> RwLockWriteGuard<'_, MainConnection> {
        self.inner.write().await
    }

    pub(super) async fn shutdown(&self) {
        self.inner.write().await.shutdown();
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        handle: SenderPoolHandle,
        session: Arc<TdlSession>,
        config: BackendConfig,
    ) -> Self {
        Self::new(
            MainConnection {
                handle,
                generation: 0,
                shut_down: false,
                _bridge: None,
                runner_task: tokio::spawn(std::future::pending()),
                updates_task: tokio::spawn(std::future::pending()),
            },
            session,
            config,
        )
    }
}

pub(crate) fn spawn_sender_pool<S>(
    session: Arc<S>,
    config: &BackendConfig,
    use_ipv6: bool,
    proxy_url: Option<&str>,
) -> (SenderPoolHandle, JoinHandle<()>, JoinHandle<()>)
where
    S: grammers_session::Session + 'static,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    let mut params = ConnectionParams {
        device_model: config.device_model.clone(),
        system_version: config.system_version.clone(),
        app_version: config.app_version.clone(),
        system_lang_code: config.lang_code.clone(),
        lang_code: config.lang_code.clone(),
        use_ipv6,
        transport: Box::new(|| Box::new(transport::Full::new())),
        ..ConnectionParams::default()
    };
    params.proxy_url = proxy_url.map(str::to_owned);
    params.retry_policy = Box::new(NoRetries);

    let pool = SenderPool::with_configuration(session, config.api_id, params);
    let handle = pool.handle.thin.clone();
    let mut updates = pool.updates;
    let runner_task = tokio::spawn(pool.runner.run());
    let updates_task = tokio::spawn(async move { while updates.recv().await.is_some() {} });
    (handle, runner_task, updates_task)
}

pub(super) async fn spawn_main_connection(
    session: &Arc<TdlSession>,
    config: &BackendConfig,
    proxy: &ProxyConfig,
) -> Result<(MainConnection, Option<Zeroizing<String>>), ProtocolError> {
    let bridge = if proxy.is_proxied() {
        Some(
            LoopbackSocksBridge::start_with_timeout(proxy.clone(), config.reconnect_timeout)
                .await?,
        )
    } else {
        None
    };
    let proxy_url = bridge.as_ref().map(LoopbackSocksBridge::socks5_url);

    let adapter = Arc::new(session.adapter());
    let (handle, runner_task, updates_task) = spawn_sender_pool(
        adapter,
        config,
        config.use_ipv6,
        proxy_url.as_deref().map(String::as_str),
    );

    Ok((
        MainConnection {
            handle,
            generation: 0,
            shut_down: false,
            _bridge: bridge,
            runner_task,
            updates_task,
        },
        proxy_url,
    ))
}
