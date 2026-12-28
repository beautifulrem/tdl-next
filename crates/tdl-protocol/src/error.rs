use grammers_mtsender::{InvocationError, RpcError};
use thiserror::Error;

use crate::types::CdnRedirectInfo;

/// Typed MTProto and transport errors exposed by `tdl-protocol`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProtocolError {
    #[error("flood wait of {seconds}s required (premium_throttle={premium})")]
    FloodWait { seconds: u32, premium: bool },

    #[error("flood wait of {seconds}s required on DC {dc_id} (premium_throttle={premium})")]
    DcFloodWait {
        dc_id: i32,
        seconds: u32,
        premium: bool,
    },

    #[error("slowmode wait of {seconds}s required")]
    SlowmodeWait { seconds: u32 },

    #[error("file stored on DC {dc_id}")]
    FileMigrate { dc_id: i32 },

    #[error("phone account belongs on DC {dc_id}")]
    PhoneMigrate { dc_id: i32 },

    #[error("network redirect to DC {dc_id}")]
    NetworkMigrate { dc_id: i32 },

    #[error("user belongs on DC {dc_id}")]
    UserMigrate { dc_id: i32 },

    #[error("file reference expired")]
    FileReferenceExpired,

    #[error("CDN redirect to DC {}", .0.dc_id)]
    CdnRedirect(Box<CdnRedirectInfo>),

    #[error("CDN file hash mismatch at offset {offset} (limit {limit})")]
    CdnHashMismatch { offset: u64, limit: usize },

    #[error("auth key duplicated; re-authentication required")]
    AuthKeyDuplicated,

    #[error("session is no longer authorized; sign in again")]
    AuthKeyUnregistered,

    #[error("takeout initialization delayed for {seconds}s")]
    TakeoutInitDelay { seconds: u32 },

    #[error("sign-up with an official client is required")]
    SignUpRequired,

    #[error("two-factor password required")]
    PasswordRequired,

    #[error("invalid verification code")]
    InvalidCode,

    #[error("invalid two-factor password")]
    InvalidPassword { hint: Option<String> },

    #[error("invalid chunk specification: {0}")]
    InvalidChunkSpec(String),

    #[error("invalid Telegram link: {0}")]
    InvalidLink(String),

    #[error("proxy error: {0}")]
    ProxyError(String),

    #[error("transient disconnect: {0}")]
    TransientDisconnect(String),

    #[error("permission denied: {0}")]
    PermissionDenied(String),

    #[error("forwarding restricted in source chat")]
    ForwardsRestricted,

    #[error("dropping author is forbidden when forwarding")]
    DropAuthorForbidden,

    #[error("not found: {0}")]
    NotFound(String),

    #[error("server rejected input: {0}")]
    InvalidInput(String),

    #[error("protocol violation: {0}")]
    ProtocolViolation(String),
}

impl ProtocolError {
    pub(crate) fn from_rpc_error(err: &RpcError) -> Self {
        if err.name != "SESSION_PASSWORD_NEEDED" {
            tracing::debug!(
                rpc_code = err.code,
                rpc_name = %err.name,
                rpc_value = ?err.value,
                raw = %err,
                "Telegram MTProto RPC error"
            );
        }
        match err.name.as_str() {
            "FLOOD_WAIT" => Self::FloodWait {
                seconds: err.value.unwrap_or(1),
                premium: false,
            },
            "FLOOD_PREMIUM_WAIT" => Self::FloodWait {
                seconds: err.value.unwrap_or(1),
                premium: true,
            },
            "SLOWMODE_WAIT" => Self::SlowmodeWait {
                seconds: err.value.unwrap_or(1),
            },
            "TAKEOUT_INIT_DELAY" => Self::TakeoutInitDelay {
                seconds: err.value.unwrap_or(1),
            },
            "FILE_MIGRATE" => Self::migrate_or_violation(err, |dc_id| Self::FileMigrate { dc_id }),
            "PHONE_MIGRATE" => {
                Self::migrate_or_violation(err, |dc_id| Self::PhoneMigrate { dc_id })
            }
            "NETWORK_MIGRATE" => {
                Self::migrate_or_violation(err, |dc_id| Self::NetworkMigrate { dc_id })
            }
            "USER_MIGRATE" => Self::migrate_or_violation(err, |dc_id| Self::UserMigrate { dc_id }),
            name if name.starts_with("FILE_REFERENCE_")
                && (name.ends_with("_EXPIRED")
                    || name.ends_with("_INVALID")
                    || name.ends_with("_EMPTY")) =>
            {
                Self::FileReferenceExpired
            }
            "AUTH_KEY_DUPLICATED" => Self::AuthKeyDuplicated,
            "AUTH_KEY_UNREGISTERED"
            | "AUTH_KEY_INVALID"
            | "SESSION_REVOKED"
            | "SESSION_EXPIRED" => Self::AuthKeyUnregistered,
            "SESSION_PASSWORD_NEEDED" => Self::PasswordRequired,
            "PHONE_CODE_INVALID" | "PHONE_CODE_EXPIRED" | "PHONE_CODE_EMPTY" => Self::InvalidCode,
            "PASSWORD_HASH_INVALID" => Self::InvalidPassword { hint: None },
            "FILE_TOKEN_INVALID" | "REQUEST_TOKEN_INVALID" | "CDN_METHOD_INVALID" => {
                Self::ProtocolViolation(err.to_string())
            }
            "CHAT_FORWARDS_RESTRICTED" => Self::ForwardsRestricted,
            "DROP_AUTHOR_FORBIDDEN" => Self::DropAuthorForbidden,
            // sendMedia reports these refusals with 406. Keep unrecognized
            // responses ambiguous so an upload cannot be resent blindly.
            "TOPIC_CLOSED" if err.code == 406 => {
                Self::PermissionDenied("this forum topic is closed".to_string())
            }
            "ALLOW_PAYMENT_REQUIRED" if err.code == 406 => {
                Self::PermissionDenied("sending to this chat requires paid messaging".to_string())
            }
            "TOPIC_DELETED" if err.code == 406 => {
                Self::NotFound("this forum topic was deleted".to_string())
            }
            "CHANNEL_PRIVATE" => Self::PermissionDenied(
                "this channel or group is private or you no longer have access".to_string(),
            ),
            "USER_NOT_PARTICIPANT" => {
                Self::PermissionDenied("you are not a member of this chat".to_string())
            }
            "CHAT_ADMIN_REQUIRED" => Self::PermissionDenied(
                "administrator permissions are required in this chat".to_string(),
            ),
            "CHAT_WRITE_FORBIDDEN" => Self::PermissionDenied(
                "you do not have permission to send messages in this chat".to_string(),
            ),
            "CHAT_SEND_MEDIA_FORBIDDEN"
            | "CHAT_SEND_DOCS_FORBIDDEN"
            | "CHAT_SEND_VIDEOS_FORBIDDEN"
            | "CHAT_SEND_PHOTOS_FORBIDDEN" => Self::PermissionDenied(
                "sending this media type is not allowed in this chat".to_string(),
            ),
            "USER_BANNED_IN_CHANNEL" => Self::PermissionDenied(
                "your account is restricted from posting in this channel".to_string(),
            ),
            "CHANNEL_INVALID" => {
                let msg = "channel or group was not found or is no longer accessible".to_string();
                if err.code == 401 || err.code == 403 {
                    Self::PermissionDenied(msg)
                } else {
                    Self::NotFound(msg)
                }
            }
            "USERNAME_NOT_OCCUPIED" => Self::NotFound(
                "no Telegram user, group, or channel matches that username".to_string(),
            ),
            "USERNAME_INVALID" => Self::NotFound("that Telegram username is not valid".to_string()),
            "CHANNEL_FORUM_MISSING" => {
                Self::NotFound("this chat does not have forum topics enabled".to_string())
            }
            "MESSAGE_ID_INVALID" | "MSG_ID_INVALID" => {
                Self::NotFound("that message was not found or was deleted".to_string())
            }
            "PEER_ID_INVALID" => Self::NotFound("chat or user was not found".to_string()),
            "LOCATION_INVALID" => {
                Self::NotFound("file location is no longer available".to_string())
            }
            "CHAT_ID_INVALID" => Self::NotFound("chat was not found".to_string()),
            "USER_ID_INVALID" => Self::NotFound("user was not found".to_string()),
            "MEDIA_EMPTY" => Self::NotFound("message has no downloadable media".to_string()),
            _ => match err.code {
                400 => Self::InvalidInput(err.to_string()),
                401 | 403 => Self::PermissionDenied(err.to_string()),
                404 => Self::NotFound(err.to_string()),
                303 => Self::migrate_or_violation(err, |dc_id| Self::NetworkMigrate { dc_id }),
                420 => Self::FloodWait {
                    seconds: err.value.unwrap_or(1),
                    premium: false,
                },
                _ => Self::ProtocolViolation(err.to_string()),
            },
        }
    }

    fn migrate_or_violation(
        err: &grammers_mtsender::RpcError,
        make: impl FnOnce(i32) -> Self,
    ) -> Self {
        match err
            .value
            .and_then(|v| i32::try_from(v).ok())
            .filter(|&dc| dc > 0)
        {
            Some(dc_id) => make(dc_id),
            None => Self::ProtocolViolation(format!("invalid migrate DC id in RPC error: {err}")),
        }
    }

    pub(crate) fn from_invocation_error(err: InvocationError) -> Self {
        match err {
            InvocationError::Rpc(rpc) => Self::from_rpc_error(&rpc),
            InvocationError::Io(io_err) => Self::TransientDisconnect(io_err.to_string()),
            InvocationError::Transport(t_err)
            | InvocationError::Deserialize(grammers_mtproto::mtp::DeserializeError::Transport(
                t_err,
            )) => Self::TransientDisconnect(t_err.to_string()),
            InvocationError::Deserialize(d_err) => Self::ProtocolViolation(d_err.to_string()),
            InvocationError::Dropped(msg) => Self::TransientDisconnect(msg.to_string()),
            InvocationError::InvalidDc => Self::NotFound("invalid datacenter ID".to_string()),
            InvocationError::Authentication(a_err) => Self::ProtocolViolation(a_err.to_string()),
            InvocationError::Session(s_err) => Self::ProtocolViolation(s_err.to_string()),
        }
    }
}

const _: () = assert!(std::mem::size_of::<ProtocolError>() <= 128);

/// Returns `true` when `err` is an MTProto `-404` transport rejection (`AUTH_KEY_UNREGISTERED`),
/// matching both direct `InvocationError::Transport` and `grammers-mtproto`'s wrapped
/// `InvocationError::Deserialize(DeserializeError::Transport(_))` form.
pub(crate) fn is_transport_404(err: &InvocationError) -> bool {
    matches!(
        err,
        InvocationError::Transport(grammers_mtproto::transport::Error::BadStatus { status: 404 })
            | InvocationError::Deserialize(grammers_mtproto::mtp::DeserializeError::Transport(
                grammers_mtproto::transport::Error::BadStatus { status: 404 }
            ))
    )
}

pub(crate) fn require_rpc_success(method: &str, success: bool) -> Result<(), ProtocolError> {
    if success {
        Ok(())
    } else {
        Err(ProtocolError::ProtocolViolation(format!(
            "{method} returned false"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_acknowledgement_is_an_error_even_after_a_successful_rpc() {
        let method = "account.finishTakeoutSession";
        assert!(require_rpc_success(method, true).is_ok());
        assert!(matches!(require_rpc_success(method, false),
            Err(ProtocolError::ProtocolViolation(msg)) if msg.contains(method)
        ));
    }

    fn rpc(code: i32, name: &str) -> RpcError {
        RpcError {
            code,
            name: name.to_string(),
            value: None,
            caused_by: None,
        }
    }

    /// The wire error strings with a number in them, parsed the way grammers parses a server's
    /// `rpc_error`, map to the wait or migration they name.
    #[test]
    fn wire_errors_with_a_value_map_to_their_wait_or_dc() {
        for (code, message, want) in [
            (
                420,
                "FLOOD_WAIT_5",
                ProtocolError::FloodWait {
                    seconds: 5,
                    premium: false,
                },
            ),
            (
                420,
                "FLOOD_PREMIUM_WAIT_12",
                ProtocolError::FloodWait {
                    seconds: 12,
                    premium: true,
                },
            ),
            (
                420,
                "SLOWMODE_WAIT_7",
                ProtocolError::SlowmodeWait { seconds: 7 },
            ),
            (
                420,
                "TAKEOUT_INIT_DELAY_30",
                ProtocolError::TakeoutInitDelay { seconds: 30 },
            ),
            (
                303,
                "FILE_MIGRATE_4",
                ProtocolError::FileMigrate { dc_id: 4 },
            ),
        ] {
            let err = RpcError::from(grammers_tl_types::types::RpcError {
                error_code: code,
                error_message: message.to_string(),
            });
            assert_eq!(ProtocolError::from_rpc_error(&err), want, "{message}");
        }
    }

    #[test]
    fn unclassified_400_maps_to_invalid_input() {
        for name in [
            "PHOTO_SAVE_FILE_INVALID",
            "MEDIA_CAPTION_TOO_LONG",
            "SOME_NEW_400",
        ] {
            let err = ProtocolError::from_rpc_error(&rpc(400, name));
            assert!(
                matches!(err, ProtocolError::InvalidInput(_)),
                "{name} must map to InvalidInput, got {err:?}"
            );
            assert!(err.to_string().contains(name));
        }
    }

    #[test]
    fn only_explicit_406_rejections_are_safe_to_retry() {
        for name in ["TOPIC_CLOSED", "ALLOW_PAYMENT_REQUIRED"] {
            assert!(matches!(
                ProtocolError::from_rpc_error(&rpc(406, name)),
                ProtocolError::PermissionDenied(_)
            ));
        }
        assert!(matches!(
            ProtocolError::from_rpc_error(&rpc(406, "TOPIC_DELETED")),
            ProtocolError::NotFound(_)
        ));
        for (code, name) in [(406, "UNKNOWN_RESPONSE"), (500, "TOPIC_CLOSED")] {
            assert!(matches!(
                ProtocolError::from_rpc_error(&rpc(code, name)),
                ProtocolError::ProtocolViolation(_)
            ));
        }
    }

    #[test]
    fn other_error_codes_keep_existing_mapping() {
        assert!(matches!(
            ProtocolError::from_rpc_error(&rpc(403, "WHATEVER")),
            ProtocolError::PermissionDenied(_)
        ));
        assert!(matches!(
            ProtocolError::from_rpc_error(&rpc(500, "INTERNAL")),
            ProtocolError::ProtocolViolation(_)
        ));
        for name in [
            "FILE_REFERENCE_EXPIRED",
            "FILE_REFERENCE_EMPTY",
            "FILE_REFERENCE_0_EMPTY",
            "FILE_REFERENCE_1_EXPIRED",
            "FILE_REFERENCE_2_INVALID",
        ] {
            assert!(
                matches!(
                    ProtocolError::from_rpc_error(&rpc(400, name)),
                    ProtocolError::FileReferenceExpired
                ),
                "{name} must map to FileReferenceExpired"
            );
        }
    }

    #[test]
    fn wrapped_transport_deserialize_error_maps_to_transient_disconnect() {
        use grammers_mtproto::{mtp::DeserializeError, transport};

        for status in [404, 429] {
            let err = ProtocolError::from_invocation_error(InvocationError::Deserialize(
                DeserializeError::Transport(transport::Error::BadStatus { status }),
            ));
            assert!(
                matches!(err, ProtocolError::TransientDisconnect(_)),
                "status {status} must map to TransientDisconnect, got {err:?}"
            );
        }

        let non_transport = ProtocolError::from_invocation_error(InvocationError::Deserialize(
            DeserializeError::UnexpectedConstructor { id: 0xdead_beef },
        ));
        assert!(
            matches!(non_transport, ProtocolError::ProtocolViolation(_)),
            "non-transport DeserializeError must stay ProtocolViolation, got {non_transport:?}"
        );
    }

    #[test]
    fn auth_key_unregistered_maps_to_auth_error() {
        for (code, name) in [
            (401, "AUTH_KEY_UNREGISTERED"),
            (400, "AUTH_KEY_UNREGISTERED"),
            (401, "SESSION_REVOKED"),
            (401, "SESSION_EXPIRED"),
        ] {
            let err = ProtocolError::from_rpc_error(&rpc(code, name));
            assert_eq!(err, ProtocolError::AuthKeyUnregistered, "{code} {name}");
            assert!(!err.to_string().contains(name));
        }
    }

    #[test]
    fn common_rpc_errors_translate_to_plain_language() {
        let cases = [
            (400, "CHANNEL_PRIVATE", true),
            (403, "CHANNEL_PRIVATE", true),
            (400, "USER_NOT_PARTICIPANT", true),
            (403, "CHAT_WRITE_FORBIDDEN", true),
            (403, "CHAT_ADMIN_REQUIRED", true),
            (406, "TOPIC_CLOSED", true),
            (406, "ALLOW_PAYMENT_REQUIRED", true),
            (400, "USERNAME_NOT_OCCUPIED", false),
            (400, "USERNAME_INVALID", false),
            (406, "TOPIC_DELETED", false),
            (400, "MESSAGE_ID_INVALID", false),
            (404, "LOCATION_INVALID", false),
        ];
        for (code, name, is_permission) in cases {
            let err = ProtocolError::from_rpc_error(&rpc(code, name));
            if is_permission {
                assert!(
                    matches!(err, ProtocolError::PermissionDenied(_)),
                    "{name} expected PermissionDenied, got {err:?}"
                );
            } else {
                assert!(
                    matches!(err, ProtocolError::NotFound(_)),
                    "{name} expected NotFound, got {err:?}"
                );
            }
            let rendered = err.to_string();
            assert!(
                !rendered.contains(name),
                "raw RPC token {name} leaked into user-facing message: {rendered}"
            );
        }
    }

    #[test]
    fn cdn_token_rpc_errors_preserve_rpc_format_in_protocol_violation() {
        for name in [
            "FILE_TOKEN_INVALID",
            "REQUEST_TOKEN_INVALID",
            "CDN_METHOD_INVALID",
        ] {
            let err = ProtocolError::from_rpc_error(&rpc(400, name));
            assert_eq!(
                err,
                ProtocolError::ProtocolViolation(format!("rpc error 400: {name}")),
                "{name} must preserve rpc error format"
            );
        }
    }
}
