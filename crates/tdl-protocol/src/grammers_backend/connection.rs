use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use grammers_mtproto::transport;
use grammers_mtsender::{
    AutoSleep, ConnectionParams, InvocationError, NoRetries, RetryPolicy, SenderPool,
    SenderPoolHandle,
};
use grammers_tl_types as tl;
use tokio::task::JoinHandle;

use super::BackendConfig;
use crate::error::ProtocolError;
use crate::proxy::{LoopbackSocksBridge, ProxyConfig};
use crate::session::TdlSession;
use crate::timeout::with_timeout;

/// Retries RPCs through flood waits up to the configured threshold (three tries,
/// treating one-second I/O errors as flood), or not at all when auto-sleep is disabled.
pub(crate) fn retry_policy(auto_sleep_threshold: Option<Duration>) -> Box<dyn RetryPolicy> {
    match auto_sleep_threshold {
        Some(threshold) => Box::new(AutoSleep {
            tries: NonZeroU32::new(3).unwrap_or(NonZeroU32::MIN),
            threshold,
            io_errors_as_flood_of: Some(Duration::from_secs(1)),
        }),
        None => Box::new(NoRetries),
    }
}

pub(crate) async fn invoke_dc_raw_with_timeout<R: tl::RemoteCall>(
    handle: &SenderPoolHandle,
    dc_id: i32,
    request: &R,
    timeout: Option<Duration>,
) -> Result<R::Return, InvocationError> {
    let fut = handle.invoke_in_dc(dc_id, request);
    let fut = async move {
        with_timeout(timeout, fut).await.unwrap_or_else(|dur| {
            Err(InvocationError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("MTProto RPC to DC {dc_id} timed out after {dur:?}"),
            )))
        })
    };
    crate::net_status::track(dc_id, fut).await
}

pub(crate) async fn invoke_dc_with_timeout<R: tl::RemoteCall>(
    handle: &SenderPoolHandle,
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
    _bridge: Option<LoopbackSocksBridge>,
    runner_task: JoinHandle<()>,
    updates_task: JoinHandle<()>,
}

impl Drop for MainConnection {
    fn drop(&mut self) {
        self.handle.quit();
        self.runner_task.abort();
        self.updates_task.abort();
    }
}

pub(crate) fn spawn_sender_pool<S>(
    session: Arc<S>,
    config: &BackendConfig,
    proxy_url: Option<String>,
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
        use_ipv6: config.use_ipv6,
        transport: Box::new(|| Box::new(transport::Full::new())),
        ..ConnectionParams::default()
    };
    params.proxy_url = proxy_url;
    params.retry_policy = retry_policy(config.auto_sleep_threshold);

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
) -> Result<(MainConnection, Option<String>), ProtocolError> {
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
    let (handle, runner_task, updates_task) = spawn_sender_pool(adapter, config, proxy_url.clone());

    Ok((
        MainConnection {
            handle,
            _bridge: bridge,
            runner_task,
            updates_task,
        },
        proxy_url,
    ))
}
