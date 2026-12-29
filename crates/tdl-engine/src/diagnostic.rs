//! Unified user-facing error diagnostics shared by CLI and TUI.

use tdl_core::text::sanitize_single_line;

use crate::error::EngineError;

/// Plain-language diagnostic view of an [`EngineError`], shared by CLI and TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorDiagnostic {
    /// Concise, plain-language explanation of what failed.
    pub summary: String,
    /// Optional actionable next step for the user.
    pub hint: Option<String>,
    /// Optional technical detail shown only with `--debug` or `--verbose`.
    pub detail: Option<String>,
}

impl ErrorDiagnostic {
    /// Extra context for verbose text and JSON reports.
    pub fn verbose_detail(&self, verbose: bool) -> Option<&str> {
        self.detail
            .as_deref()
            .filter(|d| verbose && !d.is_empty() && *d != self.summary)
    }

    /// Formats a concise single-line message suitable for TUI status banners.
    ///
    /// Places the plain-language summary first so single-line truncation in narrow
    /// terminals always preserves the core reason before trimming the hint.
    pub fn compact(&self) -> String {
        let summary = sanitize_single_line(&self.summary);
        match self
            .hint
            .as_deref()
            .map(sanitize_single_line)
            .filter(|h| !h.is_empty())
        {
            Some(hint) => format!("{summary} — {hint}"),
            None => summary,
        }
    }
}

impl EngineError {
    /// An RPC response proves Telegram was reachable. Proxy advice is misleading in that case.
    pub fn is_connection_failure(&self) -> bool {
        matches!(self, Self::Protocol(msg) if protocol_rpc(msg).is_none())
    }

    /// Produces a user-facing [`ErrorDiagnostic`] with a plain-language summary,
    /// optional recovery hint, and optional technical detail for debug output.
    pub fn diagnostic(&self) -> ErrorDiagnostic {
        match self {
            Self::Canceled => ErrorDiagnostic {
                summary: "Operation canceled".to_string(),
                hint: None,
                detail: None,
            },
            Self::InvalidInput(msg) => {
                if let Some((plain, raw)) = translate_embedded_rpc(msg) {
                    ErrorDiagnostic {
                        summary: plain.to_string(),
                        hint: Some("Check your command arguments and try again.".to_string()),
                        detail: Some(raw),
                    }
                } else if let Some(reason) = extract_rpc_reason(msg) {
                    let clean = sanitize_single_line(msg);
                    ErrorDiagnostic {
                        summary: format!("Telegram rejected the request ({reason})"),
                        hint: Some(
                            "Check the command arguments and try again (use --debug for RPC details)."
                                .to_string(),
                        ),
                        detail: Some(clean),
                    }
                } else {
                    ErrorDiagnostic {
                        summary: format_with_prefix("Invalid input", msg),
                        hint: Some(
                            "Check the command arguments and try again (see --help).".to_string(),
                        ),
                        detail: None,
                    }
                }
            }
            Self::InvalidPlan(reason) => ErrorDiagnostic {
                summary: format!("Invalid transfer plan: {reason}"),
                hint: Some(
                    "Generate a fresh plan with --dry-run --plan for uploads or --dry-run --json for downloads and forwards.".to_string(),
                ),
                detail: None,
            },
            Self::PlanChanged(changes) => ErrorDiagnostic {
                summary: format!(
                    "Transfer plan changed: {}",
                    crate::services::plan::describe_changes(changes)
                ),
                hint: Some(
                    "Re-run with --dry-run to inspect the updated plan before approving it."
                        .to_string(),
                ),
                detail: None,
            },
            Self::UnsafePath(msg) => ErrorDiagnostic {
                summary: format_with_prefix("Output path is not allowed for safety reasons", msg),
                hint: Some(
                    "Choose a destination inside the output directory without path traversal."
                        .to_string(),
                ),
                detail: Some(sanitize_single_line(msg)),
            },
            Self::NotFound(msg) => access_diagnostic(
                "Not found",
                msg,
                "Check that the chat, message, or file exists and is accessible to your account.",
            ),
            Self::PermissionDenied(msg) => access_diagnostic(
                "Permission denied",
                msg,
                "Verify that your account has access to this chat or local path.",
            ),
            Self::Policy(msg) => ErrorDiagnostic {
                summary: format_with_prefix("Blocked by policy", msg),
                hint: Some(
                    "Check policy environment variables such as TDLN_READ_ONLY or allowlist settings."
                        .to_string(),
                ),
                detail: None,
            },
            Self::AuthError(msg) if session_rejected(msg) => ErrorDiagnostic {
                summary: "Telegram rejected this session".into(),
                hint: Some(
                    "To reuse a saved namespace, back up its data first. `tdln logout <NAMESPACE>` deletes local data and may not end the remote session. Then run `tdln login` in that namespace.".into(),
                ),
                detail: Some(sanitize_single_line(msg)),
            },
            Self::AuthError(msg) => {
                let (summary, detail) = match translate_embedded_rpc(msg) {
                    Some((plain, raw)) => (plain.to_string(), Some(raw)),
                    None => {
                        let clean = sanitize_single_line(msg);
                        if clean.is_empty() {
                            ("Authentication required".to_string(), None)
                        } else {
                            (clean, None)
                        }
                    }
                };
                ErrorDiagnostic {
                    summary,
                    hint: Some(if msg.starts_with("not logged in for namespace '") || msg.ends_with("is not signed in") {
                        "Run `tdln login` with an unused namespace. If a saved profile reserves this name, back up its data before clearing it to reuse the name.".into()
                    } else {
                        "Run `tdln login` to sign in.".into()
                    }),
                    detail,
                }
            }
            // Only the interactive password prompt should show the account's own hint.
            Self::InvalidPassword { .. } => ErrorDiagnostic {
                summary: "Invalid 2FA password".to_string(),
                hint: Some("Check your two-factor password and try again.".to_string()),
                detail: None,
            },
            Self::RateLimited { seconds, .. } => {
                let summary = if *seconds == 0 {
                    "Telegram temporarily rate-limited this request".to_string()
                } else {
                    format!("Telegram rate-limited this request for {seconds}s")
                };
                let hint = if *seconds > 0 {
                    format!(
                        "Wait {seconds}s and try again, or lower concurrency with --threads / --limit."
                    )
                } else {
                    "Wait a moment and try again, or lower concurrency with --threads / --limit."
                        .to_string()
                };
                ErrorDiagnostic {
                    summary,
                    hint: Some(hint),
                    detail: None,
                }
            }
            Self::Protocol(msg) => {
                let clean = sanitize_single_line(msg);
                if let Some((raw, reason)) = protocol_rpc(msg) {
                    let summary = translate_embedded_rpc(raw)
                        .map(|(plain, _)| plain.to_string())
                        .unwrap_or_else(|| format!("Telegram rejected the request ({reason})"));
                    return ErrorDiagnostic {
                        summary,
                        hint: Some("Use --debug for the full Telegram error.".into()),
                        detail: Some(clean),
                    };
                }
                ErrorDiagnostic {
                    summary: if clean.is_empty() {
                        "Could not communicate with Telegram".to_string()
                    } else {
                        format!("Network/protocol error: {clean}")
                    },
                    hint: Some(
                        "Check your network connection or proxy settings and try again."
                            .to_string(),
                    ),
                    detail: (!clean.is_empty()).then_some(clean),
                }
            }
            Self::HttpStatus {
                status,
                retry_after,
                detail,
            } => {
                let summary = match *status {
                    429 => "Remote server rate-limited the request".to_string(),
                    401 | 403 => "Remote server denied access to the request".to_string(),
                    404 => "Requested resource was not found on the remote server".to_string(),
                    500..=599 => "Remote server returned a temporary error".to_string(),
                    _ => format!("Remote server returned HTTP {status}"),
                };
                let hint = if let Some(secs) = retry_after {
                    format!("Wait {secs}s and try again.")
                } else if self.is_retryable() {
                    "This is usually temporary; wait a moment and try again.".to_string()
                } else {
                    "Check your network, proxy, or target URL and try again.".to_string()
                };
                ErrorDiagnostic {
                    summary,
                    hint: Some(hint),
                    detail: Some(format!("HTTP {status}: {}", sanitize_single_line(detail))),
                }
            }
            Self::InvalidResponse(msg) => {
                let clean = sanitize_single_line(msg);
                let hint = if clean.contains("--restart")
                    || clean.contains("check the destination")
                    || clean.contains("delivery")
                {
                    "Check the destination before retrying or using --restart to avoid duplicate sends."
                } else {
                    "Try again later; if the problem persists, re-run with --debug."
                };
                ErrorDiagnostic {
                    summary: format_with_prefix("Unexpected server response", &clean),
                    hint: Some(hint.to_string()),
                    detail: (!clean.is_empty()).then_some(clean),
                }
            }
            Self::Recovery { source, paths } => {
                let mut diagnostic = source.diagnostic();
                diagnostic.summary.push_str(&format!(". Quarantined files remain at {paths:?}"));
                diagnostic
            }
            Self::Storage(msg) | Self::LocalStoreCorrupted(msg) => {
                let clean = sanitize_single_line(msg);
                let hint = if matches!(self, Self::LocalStoreCorrupted(_)) {
                    "Verify TDLN_VAULT_PASSPHRASE if using an encrypted vault, or run `tdln recover --replace-corrupt -f <FILE>` to quarantine corrupted local files and restore from backup."
                } else {
                    "Run `tdln doctor` to inspect local database and secret store health."
                };
                ErrorDiagnostic {
                    summary: format_with_prefix("Storage error", &clean),
                    hint: Some(hint.to_string()),
                    detail: (!clean.is_empty()).then_some(clean),
                }
            }
            Self::UnsupportedSchemaVersion { found, supported } => ErrorDiagnostic {
                summary: format!(
                    "Database schema version v{found} is newer than this binary supports (supported: v{supported})"
                ),
                hint: Some(
                    "Upgrade `tdln` to a newer version, or restore a pre-upgrade backup with `tdln recover` into a clean data directory."
                        .to_string(),
                ),
                detail: Some(format!(
                    "SQLite PRAGMA user_version={found}, max supported={supported}"
                )),
            },
            Self::UnsupportedVaultVersion { found } => ErrorDiagnostic {
                summary: format!(
                    "Secret vault uses unsupported KDF version {found} (created by a newer version of `tdln`)"
                ),
                hint: Some(
                    "Upgrade `tdln` to a newer version, or restore a pre-upgrade backup with `tdln recover` into a clean data directory."
                        .to_string(),
                ),
                detail: Some(format!("vault.enc kdf_kind={found}")),
            },
            Self::DiskFull { path, detail } => ErrorDiagnostic {
                summary: format!("Not enough disk space at '{}'", sanitize_single_line(path)),
                hint: Some(
                    "Free up disk space or choose another destination with -d/--dir.".to_string(),
                ),
                detail: Some(sanitize_single_line(detail)),
            },
            Self::Io(msg) => {
                let clean = sanitize_single_line(msg);
                ErrorDiagnostic {
                    summary: format_with_prefix("Disk I/O error", &clean),
                    hint: Some(
                        "Check that the file path exists and is readable and writable."
                            .to_string(),
                    ),
                    detail: (!clean.is_empty()).then_some(clean),
                }
            }
            Self::Integrity(msg) => {
                let clean = sanitize_single_line(msg);
                ErrorDiagnostic {
                    summary: format_with_prefix("Integrity verification failed", &clean),
                    hint: Some(
                        "Re-run the command to download or verify the file again.".to_string(),
                    ),
                    detail: (!clean.is_empty()).then_some(clean),
                }
            }
            Self::InvalidState(id, state) => ErrorDiagnostic {
                summary: "Transfer is not in a valid state for this action".to_string(),
                hint: Some("Refresh transfer status and try again.".to_string()),
                detail: Some(format!("task {id} in state {state}")),
            },
        }
    }
}

fn format_with_prefix(prefix: &str, msg: &str) -> String {
    let clean = sanitize_single_line(msg);
    if clean.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}: {clean}")
    }
}

fn access_diagnostic(prefix: &str, msg: &str, hint: &str) -> ErrorDiagnostic {
    let (summary, detail) = if let Some((plain, raw)) = translate_embedded_rpc(msg) {
        (plain.to_string(), Some(raw))
    } else if let Some(reason) = extract_rpc_reason(msg) {
        (
            format!("{prefix} ({reason})"),
            Some(sanitize_single_line(msg)),
        )
    } else {
        (format_with_prefix(prefix, msg), None)
    };
    ErrorDiagnostic {
        summary,
        hint: Some(hint.into()),
        detail,
    }
}

fn session_rejected(msg: &str) -> bool {
    use tdl_protocol::ProtocolError;
    matches!(
        extract_rpc_reason(msg).unwrap_or(msg),
        "AUTH_KEY_UNREGISTERED"
            | "AUTH_KEY_INVALID"
            | "AUTH_KEY_DUPLICATED"
            | "SESSION_REVOKED"
            | "SESSION_EXPIRED"
    ) || msg == ProtocolError::AuthKeyUnregistered.to_string()
        || msg == ProtocolError::AuthKeyDuplicated.to_string()
}

// ProtocolError::ProtocolViolation wraps RPC errors without a typed mapping.
fn protocol_rpc(msg: &str) -> Option<(&str, &str)> {
    let raw = msg.strip_prefix("protocol violation: ").unwrap_or(msg);
    Some((raw, extract_rpc_reason(raw)?))
}

// Match the grammers RpcError display format. Local paths and namespace
// names may also contain RPC words, so never search arbitrary substrings.
fn extract_rpc_reason(msg: &str) -> Option<&str> {
    let (code, description) = msg.trim().strip_prefix("rpc error ")?.split_once(": ")?;
    code.parse::<i32>().ok()?;
    let (reason, suffix) = description.split_once(' ').unwrap_or((description, ""));
    if !suffix.is_empty() && !suffix.starts_with("caused by ") && !suffix.starts_with("(value: ") {
        return None;
    }
    (!reason.is_empty()
        && reason
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'))
    .then_some(reason)
}

/// Translates known raw MTProto RPC tokens if any slipped into an `EngineError` string,
/// returning `(plain_summary, original_detail)`.
fn translate_embedded_rpc(msg: &str) -> Option<(&'static str, String)> {
    const MAP: &[(&str, &str)] = &[
        (
            "AUTH_KEY_UNREGISTERED",
            "Session is no longer authorized; sign in again",
        ),
        (
            "CHANNEL_PRIVATE",
            "This channel or group is private or you no longer have access",
        ),
        ("USER_NOT_PARTICIPANT", "You are not a member of this chat"),
        (
            "CHAT_WRITE_FORBIDDEN",
            "You do not have permission to send messages in this chat",
        ),
        (
            "CHAT_ADMIN_REQUIRED",
            "Administrator permissions are required in this chat",
        ),
        ("TOPIC_CLOSED", "This forum topic is closed"),
        ("TOPIC_DELETED", "This forum topic was deleted"),
        (
            "ALLOW_PAYMENT_REQUIRED",
            "Sending to this chat requires paid messaging",
        ),
        (
            "USERNAME_NOT_OCCUPIED",
            "No Telegram user, group, or channel matches that username",
        ),
        ("USERNAME_INVALID", "That Telegram username is not valid"),
        (
            "CHANNEL_FORUM_MISSING",
            "This chat does not have forum topics enabled",
        ),
        (
            "MESSAGE_ID_INVALID",
            "That message was not found or was deleted",
        ),
        (
            "MSG_ID_INVALID",
            "That message was not found or was deleted",
        ),
        ("LOCATION_INVALID", "File location is no longer available"),
        (
            "CHANNEL_INVALID",
            "Channel or group was not found or is no longer accessible",
        ),
        ("PEER_ID_INVALID", "Chat or user was not found"),
        ("CHAT_ID_INVALID", "Chat was not found"),
        ("USER_ID_INVALID", "User was not found"),
    ];
    let reason = extract_rpc_reason(msg).unwrap_or_else(|| msg.trim());
    for &(token, plain) in MAP {
        if reason == token {
            return Some((plain, sanitize_single_line(msg)));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tdl_core::{Namespace, TransferId, TransferState};
    use tdl_protocol::ProtocolError;
    use tdl_storage::StorageError;

    use crate::LogoutSummary;

    #[test]
    fn secret_not_found_maps_to_auth_error_with_login_hint() {
        let err = EngineError::from(StorageError::SecretNotFound("work".to_string()));
        assert!(matches!(err, EngineError::AuthError(_)), "got {err:?}");
        let diag = err.diagnostic();
        assert!(diag.summary.contains("work"), "summary={}", diag.summary);
        assert!(
            diag.summary.to_lowercase().contains("not signed in"),
            "summary={}",
            diag.summary
        );
        assert!(
            diag.hint
                .as_deref()
                .is_some_and(|h| h.contains("tdln login")),
            "hint={:?}",
            diag.hint
        );
    }

    #[test]
    fn auth_key_unregistered_maps_to_auth_error() {
        let err = EngineError::from(ProtocolError::AuthKeyUnregistered);
        assert!(matches!(err, EngineError::AuthError(_)), "got {err:?}");
        let diag = err.diagnostic();
        assert!(!diag.summary.contains("AUTH_KEY_UNREGISTERED"));
        assert!(
            diag.hint
                .as_deref()
                .is_some_and(|h| h.contains("tdln login"))
        );
    }

    #[test]
    fn auth_recovery_distinguishes_rejected_sessions_from_missing_logins() {
        for error in [
            EngineError::from(ProtocolError::AuthKeyDuplicated),
            EngineError::from(ProtocolError::AuthKeyUnregistered),
            EngineError::AuthError("rpc error 401: SESSION_REVOKED".into()),
        ] {
            let diag = error.diagnostic();
            let hint = diag.hint.expect("recovery steps");
            assert!(hint.contains("back up"));
            assert!(hint.contains("deletes local data"));
            assert!(hint.contains("may not end the remote session"));
            assert!(
                hint.find("tdln logout").expect("cleanup")
                    < hint.find("tdln login").expect("login")
            );
        }
        for error in [
            EngineError::from(StorageError::SecretNotFound("SESSION_REVOKED".into())),
            EngineError::from(ProtocolError::InvalidCode),
        ] {
            let diag = error.diagnostic();
            assert!(!diag.compact().contains("tdln logout"));
        }
    }

    #[test]
    fn rate_limited_display_and_diagnostic_omit_premium_flag() {
        for (seconds, premium) in [(0, false), (42, true), (15, false)] {
            let err = EngineError::RateLimited { seconds, premium };
            let display = err.to_string();
            assert!(!display.contains("premium="), "display={display}");
            let diag = err.diagnostic();
            assert!(
                !diag.summary.contains("premium="),
                "summary={}",
                diag.summary
            );
            assert!(diag.hint.is_some(), "rate limit should include a hint");
        }
    }

    #[test]
    fn embedded_rpc_tokens_translate_to_plain_language_and_preserve_detail() {
        let err = EngineError::PermissionDenied("rpc error 400: CHANNEL_PRIVATE".to_string());
        let diag = err.diagnostic();
        assert!(!diag.summary.contains("CHANNEL_PRIVATE"));
        assert!(
            diag.detail
                .as_deref()
                .is_some_and(|d| d.contains("CHANNEL_PRIVATE"))
        );
        assert!(diag.hint.is_some());
    }

    #[test]
    fn every_engine_error_variant_produces_nonempty_summary() {
        let variants = vec![
            EngineError::Canceled,
            EngineError::InvalidInput("bad arg".into()),
            EngineError::InvalidPlan("bad plan"),
            EngineError::PlanChanged(serde_json::json!({})),
            EngineError::UnsafePath("../escape".into()),
            EngineError::NotFound("item".into()),
            EngineError::PermissionDenied("denied".into()),
            EngineError::Policy("read-only".into()),
            EngineError::AuthError("not signed in".into()),
            EngineError::InvalidPassword {
                hint: Some("pet".into()),
            },
            EngineError::RateLimited {
                seconds: 12,
                premium: true,
            },
            EngineError::Protocol("connection reset".into()),
            EngineError::HttpStatus {
                status: 503,
                retry_after: Some(5),
                detail: "service unavailable".into(),
            },
            EngineError::InvalidResponse("bad json".into()),
            EngineError::Storage("db locked".into()),
            EngineError::UnsupportedSchemaVersion {
                found: 5,
                supported: 4,
            },
            EngineError::UnsupportedVaultVersion { found: 99 },
            EngineError::DiskFull {
                path: "/tmp".into(),
                detail: "no space left on device".into(),
            },
            EngineError::Io("broken pipe".into()),
            EngineError::Integrity("sha256 mismatch".into()),
            EngineError::InvalidState(TransferId::new(), TransferState::Running),
        ];

        for err in variants {
            let diag = err.diagnostic();
            assert!(!diag.summary.is_empty(), "empty summary for {err:?}");
            if !matches!(err, EngineError::Canceled) {
                assert!(diag.hint.is_some(), "missing hint for {err:?}");
            }
            let compact = diag.compact();
            assert!(!compact.contains('\n'), "multiline compact: {compact:?}");
        }
    }

    #[test]
    fn logout_summary_formats_plain_language_without_bool_fields() {
        let remote_and_local = LogoutSummary {
            namespace: Namespace::new("work").expect("ns"),
            remote_logged_out: true,
            local_purged: true,
        };
        let text = remote_and_local.plain_summary();
        assert_eq!(
            text,
            "Logged out of namespace 'work' (Telegram session ended, local data removed)"
        );
        assert!(!text.contains("remote="));
        assert!(!text.contains("local_purged="));

        let local_only = LogoutSummary {
            namespace: Namespace::new("default").expect("ns"),
            remote_logged_out: false,
            local_purged: false,
        };
        assert_eq!(
            local_only.plain_summary(),
            "Logged out of namespace 'default' (local only)"
        );
    }

    #[test]
    fn invalid_response_preserves_delivery_restart_guidance() {
        let err = EngineError::InvalidResponse(
            "previous upload of 'a.bin' has incomplete delivery confirmation; check the destination before using --restart"
                .to_string(),
        );
        let diag = err.diagnostic();
        assert!(diag.summary.contains("incomplete delivery confirmation"));
        assert!(diag.summary.contains("--restart"));
        assert!(
            diag.hint.as_deref().is_some_and(
                |h| h.contains("Check the destination") && !h.contains("Try again later")
            ),
            "hint={:?}",
            diag.hint
        );
    }

    #[test]
    fn unknown_raw_rpc_preserves_reason_and_namespace_is_not_misclassified() {
        let rpc = EngineError::InvalidInput("rpc error 400: TAKEOUT_INVALID".to_string());
        let diag = rpc.diagnostic();
        assert!(
            diag.summary.contains("TAKEOUT_INVALID"),
            "summary={}",
            diag.summary
        );

        let auth = EngineError::AuthError(
            "not logged in for namespace 'CHANNEL_PRIVATE'; run `tdln login` first".to_string(),
        );
        let auth_diag = auth.diagnostic();
        assert!(
            auth_diag
                .summary
                .contains("not logged in for namespace 'CHANNEL_PRIVATE'"),
            "summary={}",
            auth_diag.summary
        );
    }

    #[test]
    fn wrapped_rpc_responses_do_not_suggest_changing_the_proxy() {
        for (reason, expected) in [
            ("INTERNAL", "Telegram rejected the request (INTERNAL)"),
            ("TOPIC_CLOSED", "This forum topic is closed"),
        ] {
            let raw = format!("rpc error 500: {reason} caused by messages.sendMessage");
            let err = EngineError::from(ProtocolError::ProtocolViolation(raw.clone()));
            assert!(!err.is_connection_failure());
            let diag = err.diagnostic();
            assert_eq!(diag.summary, expected);
            assert!(diag.verbose_detail(false).is_none());
            assert!(diag.verbose_detail(true).is_some_and(|s| s.contains(&raw)));
            assert!(!diag.compact().contains("proxy"));
        }
        let network = EngineError::Protocol("connection reset".into());
        assert!(network.is_connection_failure());
        assert!(network.diagnostic().compact().contains("proxy"));
    }

    #[test]
    fn cdn_token_rpc_violations_report_telegram_rejection_without_proxy_hint() {
        for reason in [
            "FILE_TOKEN_INVALID",
            "REQUEST_TOKEN_INVALID",
            "CDN_METHOD_INVALID",
        ] {
            let raw = format!("rpc error 400: {reason}");
            let err = EngineError::from(ProtocolError::ProtocolViolation(raw.clone()));
            assert!(!err.is_connection_failure(), "{reason}");
            let diag = err.diagnostic();
            assert_eq!(
                diag.summary,
                format!("Telegram rejected the request ({reason})")
            );
            assert!(diag.verbose_detail(false).is_none());
            assert!(diag.verbose_detail(true).is_some_and(|s| s.contains(&raw)));
            assert!(!diag.compact().contains("proxy"), "{reason}");
        }
    }

    #[test]
    fn invalid_plan_guidance_includes_the_upload_plan_flag() {
        let diag = EngineError::InvalidPlan("missing version").diagnostic();
        let hint = diag.hint.expect("recovery advice");
        assert!(hint.contains("--dry-run --plan"));
        assert!(hint.contains("--dry-run --json"));
    }

    #[test]
    fn unknown_access_rpc_keeps_only_the_exact_reason_in_normal_output() {
        for (code, reason, method) in [
            (401, "CUSTOM_REQUIRED", "messages.getHistory"),
            (403, "OTHER_CHANNEL_PRIVATE", "channels.getChannels"),
            (404, "OTHER", "CHANNEL_PRIVATE"),
        ] {
            let raw = format!("rpc error {code}: {reason} caused by {method}");
            let err = if code == 404 {
                EngineError::NotFound(raw.clone())
            } else {
                EngineError::PermissionDenied(raw.clone())
            };
            let diag = err.diagnostic();
            assert!(diag.summary.ends_with(&format!("({reason})")));
            assert!(!diag.compact().contains("rpc error"));
            assert!(!diag.compact().contains("caused by"));
            assert_eq!(diag.verbose_detail(false), None);
            assert_eq!(diag.verbose_detail(true), Some(raw.as_str()));
        }
    }

    #[test]
    fn missing_credentials_explain_the_profile_only_case() {
        for err in [
            EngineError::from(StorageError::SecretNotFound("work".to_string())),
            EngineError::AuthError("not logged in for namespace 'work'".to_string()),
        ] {
            let diag = err.diagnostic();
            let hint = diag.hint.expect("sign-in help");
            assert!(hint.contains("unused namespace"));
            assert!(hint.contains("back up"));
            assert!(hint.contains("saved profile"));
            assert!(!diag.summary.contains("run `tdln login` first"));
        }
    }

    #[test]
    fn rpc_translation_requires_the_complete_reason() {
        for text in [
            "rpc error 400 CHANNEL_PRIVATE.bin: permission denied",
            "rpc error 400: CHANNEL_PRIVATE.bin",
            "input/rpc error 400: CHANNEL_PRIVATE",
        ] {
            let diag = EngineError::PermissionDenied(text.into()).diagnostic();
            assert!(diag.summary.contains(text), "{}", diag.summary);
        }
        let rpc = "rpc error 403: CHANNEL_PRIVATE caused by channels.getChannels";
        let diag = EngineError::PermissionDenied(rpc.into()).diagnostic();
        assert!(diag.summary.contains("private"));
        assert_eq!(diag.detail.as_deref(), Some(rpc));
    }

    #[test]
    fn diagnostics_do_not_copy_account_password_hints() {
        let diag = EngineError::InvalidPassword {
            hint: Some("personal hint".into()),
        }
        .diagnostic();
        assert!(!diag.compact().contains("personal hint"));
        assert!(diag.detail.is_none());
    }

    #[test]
    fn version_mismatch_diagnostics_emit_upgrade_and_recover_guidance() {
        let schema_err = EngineError::from(StorageError::UnsupportedSchemaVersion {
            found: 5,
            supported: 4,
        });
        assert!(matches!(
            schema_err,
            EngineError::UnsupportedSchemaVersion {
                found: 5,
                supported: 4
            }
        ));
        let schema_diag = schema_err.diagnostic();
        assert!(schema_diag.summary.contains("v5"));
        assert!(schema_diag.summary.contains("v4"));
        assert!(!schema_diag.summary.to_ascii_lowercase().contains("corrupt"));
        let schema_hint = schema_diag.hint.as_deref().expect("schema hint");
        assert!(schema_hint.contains("Upgrade"), "hint={schema_hint}");
        assert!(schema_hint.contains("tdln recover"), "hint={schema_hint}");
        assert!(!schema_hint.contains("tdln doctor"), "hint={schema_hint}");

        let vault_err = EngineError::from(StorageError::UnsupportedVaultVersion { found: 99 });
        assert!(matches!(
            vault_err,
            EngineError::UnsupportedVaultVersion { found: 99 }
        ));
        let vault_diag = vault_err.diagnostic();
        assert!(vault_diag.summary.contains("99"));
        assert!(!vault_diag.summary.to_ascii_lowercase().contains("corrupt"));
        assert!(
            !vault_diag
                .summary
                .to_ascii_lowercase()
                .contains("authentication failed")
        );
        let vault_hint = vault_diag.hint.as_deref().expect("vault hint");
        assert!(vault_hint.contains("Upgrade"), "hint={vault_hint}");
        assert!(vault_hint.contains("tdln recover"), "hint={vault_hint}");
        assert!(!vault_hint.contains("tdln doctor"), "hint={vault_hint}");
    }

    #[test]
    fn engine_error_size_stays_within_128_bytes() {
        assert!(std::mem::size_of::<EngineError>() <= 128);
    }

    #[test]
    fn local_store_corruption_storage_errors_recommend_replace_corrupt_and_vault_passphrase() {
        for err in [
            EngineError::from(StorageError::DatabaseCorrupted("quick_check failed".into())),
            EngineError::from(StorageError::InvalidVaultFile(
                "invalid vault header".into(),
            )),
        ] {
            let diag = err.diagnostic();
            let hint = diag.hint.expect("corruption hint");
            assert!(
                hint.contains("--replace-corrupt"),
                "expected --replace-corrupt hint, got: {hint}"
            );
            assert!(
                hint.contains("TDLN_VAULT_PASSPHRASE"),
                "expected TDLN_VAULT_PASSPHRASE hint, got: {hint}"
            );
        }

        for non_corrupt in [
            EngineError::from(StorageError::BackupFormat(
                "invalid namespace 'database integrity check failed'".into(),
            )),
            EngineError::from(StorageError::Sqlite("not a database".into())),
            EngineError::from(StorageError::VaultCorrupted(
                "vault authentication failed".into(),
            )),
            EngineError::from(StorageError::BackupAuthFailed),
            EngineError::from(StorageError::BackupFormat("invalid JSON".into())),
            EngineError::from(StorageError::SecretStoreUnavailable(
                "vault requires TDLN_VAULT_PASSPHRASE".into(),
            )),
        ] {
            let diag = non_corrupt.diagnostic();
            let hint = diag.hint.expect("generic storage hint");
            assert!(
                hint.contains("tdln doctor"),
                "expected tdln doctor hint, got: {hint}"
            );
            assert!(
                !hint.contains("--replace-corrupt"),
                "unexpected --replace-corrupt hint for non-corruption error: {hint}"
            );
        }
    }
}
