use std::time::Duration;

use grammers_tl_types as tl;

use crate::error::{ProtocolError, require_rpc_success};
use crate::grammers_backend::{MainHandle, invoke_dc_with_timeout};
use crate::types::{TakeoutConfig, TakeoutSessionId};

/// Initializes a Telegram takeout session (`account.initTakeoutSession`).
///
/// No mutex is held across this network call (eliminating the Go `dcpool.Takeout()`
/// lock-inversion deadlock).
pub(crate) async fn init_takeout_session(
    handle: &MainHandle,
    home_dc: i32,
    config: &TakeoutConfig,
    timeout: Option<Duration>,
) -> Result<TakeoutSessionId, ProtocolError> {
    let req = tl::functions::account::InitTakeoutSession {
        contacts: config.contacts,
        message_users: config.message_users,
        message_chats: config.message_chats,
        message_megagroups: config.message_megagroups,
        message_channels: config.message_channels,
        files: config.files,
        file_max_size: config.file_max_size,
    };

    let tl::enums::account::Takeout::Takeout(res) =
        invoke_dc_with_timeout(handle, home_dc, &req, timeout).await?;

    Ok(TakeoutSessionId(res.id))
}

/// Finishes a Telegram takeout session (`account.finishTakeoutSession`).
pub(crate) async fn finish_takeout_session(
    handle: &MainHandle,
    home_dc: i32,
    takeout_id: TakeoutSessionId,
    success: bool,
    timeout: Option<Duration>,
) -> Result<(), ProtocolError> {
    let req = tl::functions::account::FinishTakeoutSession { success };
    let wrapped = wrap_with_takeout(takeout_id, req);
    let finished = invoke_dc_with_timeout(handle, home_dc, &wrapped, timeout).await?;
    require_rpc_success("account.finishTakeoutSession", finished)
}

/// Wraps an arbitrary TL `RemoteCall` inside `invokeWithTakeout`.
pub(crate) fn wrap_with_takeout<R: tl::RemoteCall>(
    takeout_id: TakeoutSessionId,
    query: R,
) -> tl::functions::InvokeWithTakeout<R> {
    tl::functions::InvokeWithTakeout {
        takeout_id: takeout_id.0,
        query,
    }
}
