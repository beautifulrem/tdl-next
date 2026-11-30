use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use grammers_crypto::two_factor_auth::{calculate_2fa, check_p_and_g};
use grammers_mtsender::{InvocationError, SenderPoolHandle};
use grammers_tl_types as tl;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::cdn::{RsaPublicKeyEntry, ensure_dc_auth_key};
use crate::error::ProtocolError;
use crate::grammers_backend::{invoke_dc_raw_with_timeout, invoke_dc_with_timeout};
use crate::session::TdlSession;

/// Token returned by `request_login_code` to complete phone/code sign-in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeToken {
    pub phone: String,
    pub phone_code_hash: String,
}

/// Opaque 2FA SRP challenge returned when `SESSION_PASSWORD_NEEDED` occurs.
#[derive(Debug, Clone)]
pub struct PasswordChallenge {
    pub hint: Option<String>,
    pub(crate) password_tl: Box<tl::types::account::Password>,
}

/// Authenticated user outcome after completing login.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthOutcome {
    pub user_id: i64,
    pub username: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub is_bot: bool,
}

/// Step result from QR login (`auth.exportLoginToken` / `auth.importLoginToken`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QrLoginStep {
    /// Display `login_url` (`tg://login?token=...`) as a QR code until `expires_unix`.
    Token {
        token: Vec<u8>,
        login_url: String,
        expires_unix: i32,
    },
    /// Token was scanned on another DC; call `import_login_token` on `dc_id`.
    MigrateTo { dc_id: i32, token: Vec<u8> },
    /// QR login completed.
    Success(AuthOutcome),
}

pub(crate) struct AuthPreauthContext<'a> {
    pub(crate) proxy_url: Option<&'a str>,
    pub(crate) test_dc_key: Option<&'a Arc<RsaPublicKeyEntry>>,
    pub(crate) use_ipv6: bool,
    pub(crate) reconnect_timeout: Option<Duration>,
}

pub(crate) async fn request_login_code_rpc(
    handle: &SenderPoolHandle,
    session: &TdlSession,
    api_id: i32,
    api_hash: &str,
    phone: &str,
    preauth: AuthPreauthContext<'_>,
) -> Result<CodeToken, ProtocolError> {
    let req = tl::functions::auth::SendCode {
        phone_number: phone.to_string(),
        api_id,
        api_hash: api_hash.to_string(),
        settings: tl::enums::CodeSettings::Settings(tl::types::CodeSettings {
            allow_flashcall: false,
            current_number: false,
            allow_app_hash: false,
            allow_missed_call: false,
            allow_firebase: false,
            unknown_number: false,
            logout_tokens: None,
            token: None,
            app_sandbox: None,
        }),
    };

    let home_dc = session.home_dc_id();
    let sent =
        match invoke_dc_raw_with_timeout(handle, home_dc, &req, preauth.reconnect_timeout).await {
            Ok(res) => res,
            Err(InvocationError::Rpc(rpc)) if rpc.code == 303 => {
                let new_dc = rpc.value.ok_or_else(|| {
                    ProtocolError::ProtocolViolation("PHONE_MIGRATE without DC id".to_string())
                })? as i32;
                if !session.has_dc_endpoint(new_dc)
                    && let Ok(tl::enums::Config::Config(cfg)) = invoke_dc_raw_with_timeout(
                        handle,
                        home_dc,
                        &tl::functions::help::GetConfig {},
                        preauth.reconnect_timeout,
                    )
                    .await
                {
                    session.absorb_tl_config(&cfg);
                }
                handle.disconnect_from_dc(home_dc);
                ensure_dc_auth_key(
                    session,
                    new_dc,
                    None,
                    preauth.proxy_url,
                    preauth.test_dc_key,
                    preauth.use_ipv6,
                    preauth.reconnect_timeout,
                )
                .await?;
                session.set_home_dc_id(new_dc);
                invoke_dc_with_timeout(handle, new_dc, &req, preauth.reconnect_timeout).await?
            }
            Err(err) => return Err(ProtocolError::from_invocation_error(err)),
        };

    match sent {
        tl::enums::auth::SentCode::Code(c) => Ok(CodeToken {
            phone: phone.to_string(),
            phone_code_hash: c.phone_code_hash,
        }),
        tl::enums::auth::SentCode::Success(_) => Err(ProtocolError::ProtocolViolation(
            "unexpected immediate auth.sentCodeSuccess".to_string(),
        )),
        tl::enums::auth::SentCode::PaymentRequired(_) => Err(ProtocolError::PermissionDenied(
            "SMS fee payment required".to_string(),
        )),
    }
}

pub(crate) async fn sign_in_code_rpc(
    handle: &SenderPoolHandle,
    session: &TdlSession,
    token: &CodeToken,
    code: &str,
    reconnect_timeout: Option<Duration>,
) -> Result<AuthOutcome, ProtocolError> {
    let home_dc = session.home_dc_id();
    let req = tl::functions::auth::SignIn {
        phone_number: token.phone.clone(),
        phone_code_hash: token.phone_code_hash.clone(),
        phone_code: Some(code.to_string()),
        email_verification: None,
    };

    match invoke_dc_raw_with_timeout(handle, home_dc, &req, reconnect_timeout).await {
        Ok(tl::enums::auth::Authorization::Authorization(auth)) => Ok(extract_auth_outcome(auth)),
        Ok(tl::enums::auth::Authorization::SignUpRequired(_)) => Err(ProtocolError::SignUpRequired),
        Err(err) if err.is("SESSION_PASSWORD_NEEDED") => {
            let pwd = fetch_password_challenge(handle, home_dc, reconnect_timeout).await?;
            Err(ProtocolError::PasswordRequired { hint: pwd.hint })
        }
        Err(err) => Err(ProtocolError::from_invocation_error(err)),
    }
}

pub(crate) async fn fetch_password_challenge(
    handle: &SenderPoolHandle,
    home_dc: i32,
    reconnect_timeout: Option<Duration>,
) -> Result<PasswordChallenge, ProtocolError> {
    let tl::enums::account::Password::Password(pwd) = invoke_dc_with_timeout(
        handle,
        home_dc,
        &tl::functions::account::GetPassword {},
        reconnect_timeout,
    )
    .await?;
    Ok(PasswordChallenge {
        hint: pwd.hint.clone(),
        password_tl: Box::new(pwd),
    })
}

type AlgoParams<'a> = (&'a Vec<u8>, &'a Vec<u8>, &'a Vec<u8>, &'a i32);

fn extract_algo_params(algo: &tl::enums::PasswordKdfAlgo) -> Result<AlgoParams<'_>, ProtocolError> {
    match algo {
        tl::enums::PasswordKdfAlgo::Sha256Sha256Pbkdf2Hmacsha512iter100000Sha256ModPow(a) => {
            Ok((&a.salt1, &a.salt2, &a.p, &a.g))
        }
        tl::enums::PasswordKdfAlgo::Unknown => Err(ProtocolError::ProtocolViolation(
            "unsupported 2FA KDF algorithm".to_string(),
        )),
    }
}

pub(crate) async fn check_password_rpc(
    handle: &SenderPoolHandle,
    session: &TdlSession,
    challenge: &PasswordChallenge,
    password: &[u8],
    reconnect_timeout: Option<Duration>,
) -> Result<AuthOutcome, ProtocolError> {
    let home_dc = session.home_dc_id();
    let mut pwd = (*challenge.password_tl).clone();

    let algo = pwd.current_algo.as_ref().ok_or_else(|| {
        ProtocolError::ProtocolViolation("account.password missing current_algo".to_string())
    })?;
    let (_s1, _s2, p, g) = extract_algo_params(algo)?;
    let initial_p = p.clone();
    let initial_g = *g;
    let initial_valid = tokio::task::spawn_blocking(move || check_p_and_g(&initial_p, &initial_g))
        .await
        .map_err(|e| {
            ProtocolError::ProtocolViolation(format!("2FA DH validation task panicked: {e}"))
        })?;
    if !initial_valid {
        let fresh = fetch_password_challenge(handle, home_dc, reconnect_timeout).await?;
        pwd = *fresh.password_tl;
    }

    let algo = pwd.current_algo.as_ref().ok_or_else(|| {
        ProtocolError::ProtocolViolation("account.password missing current_algo".to_string())
    })?;
    let (s1, s2, p, g) = extract_algo_params(algo)?;
    let g_b = pwd.srp_b.as_ref().ok_or_else(|| {
        ProtocolError::ProtocolViolation("account.password missing srp_b".to_string())
    })?;
    let srp_id = pwd.srp_id.ok_or_else(|| {
        ProtocolError::ProtocolViolation("account.password missing srp_id".to_string())
    })?;

    let s1_owned = s1.clone();
    let s2_owned = s2.clone();
    let p_owned = p.clone();
    let g_val = *g;
    let g_b_owned = g_b.clone();
    let secure_random = pwd.secure_random.clone();
    let mut pw_owned = password.to_vec();
    let (m1, g_a) = tokio::task::spawn_blocking(move || {
        let res = if !check_p_and_g(&p_owned, &g_val) {
            Err(ProtocolError::ProtocolViolation(
                "invalid 2FA DH parameters from server".to_string(),
            ))
        } else {
            Ok(calculate_2fa(
                &s1_owned,
                &s2_owned,
                &p_owned,
                &g_val,
                g_b_owned,
                secure_random,
                &pw_owned,
            ))
        };
        pw_owned.zeroize();
        res
    })
    .await
    .map_err(|e| ProtocolError::ProtocolViolation(format!("2FA SRP task panicked: {e}")))??;
    let req = tl::functions::auth::CheckPassword {
        password: tl::enums::InputCheckPasswordSrp::Srp(tl::types::InputCheckPasswordSrp {
            srp_id,
            a: g_a.to_vec(),
            m1: m1.to_vec(),
        }),
    };

    match invoke_dc_raw_with_timeout(handle, home_dc, &req, reconnect_timeout).await {
        Ok(tl::enums::auth::Authorization::Authorization(auth)) => Ok(extract_auth_outcome(auth)),
        Ok(tl::enums::auth::Authorization::SignUpRequired(_)) => Err(ProtocolError::SignUpRequired),
        Err(err) if err.is("PASSWORD_HASH_INVALID") => Err(ProtocolError::InvalidPassword {
            hint: pwd.hint.clone(),
        }),
        Err(err) => Err(ProtocolError::from_invocation_error(err)),
    }
}

pub(crate) async fn export_login_token_rpc(
    handle: &SenderPoolHandle,
    session: &TdlSession,
    api_id: i32,
    api_hash: &str,
    except_ids: &[i64],
    reconnect_timeout: Option<Duration>,
) -> Result<QrLoginStep, ProtocolError> {
    let home_dc = session.home_dc_id();
    let req = tl::functions::auth::ExportLoginToken {
        api_id,
        api_hash: api_hash.to_string(),
        except_ids: except_ids.to_vec(),
    };
    let res = invoke_dc_with_timeout(handle, home_dc, &req, reconnect_timeout).await?;
    map_login_token(session, res)
}

pub(crate) async fn import_login_token_rpc(
    handle: &SenderPoolHandle,
    session: &TdlSession,
    dc_id: i32,
    token: &[u8],
    preauth: AuthPreauthContext<'_>,
) -> Result<QrLoginStep, ProtocolError> {
    let old_home_dc = session.home_dc_id();
    if !session.has_dc_endpoint(dc_id)
        && let Ok(tl::enums::Config::Config(cfg)) = invoke_dc_raw_with_timeout(
            handle,
            old_home_dc,
            &tl::functions::help::GetConfig {},
            preauth.reconnect_timeout,
        )
        .await
    {
        session.absorb_tl_config(&cfg);
    }
    ensure_dc_auth_key(
        session,
        dc_id,
        None,
        preauth.proxy_url,
        preauth.test_dc_key,
        preauth.use_ipv6,
        preauth.reconnect_timeout,
    )
    .await?;
    session.set_home_dc_id(dc_id);
    let req = tl::functions::auth::ImportLoginToken {
        token: token.to_vec(),
    };
    let res = invoke_dc_with_timeout(handle, dc_id, &req, preauth.reconnect_timeout).await?;
    map_login_token(session, res)
}

fn map_login_token(
    _session: &TdlSession,
    res: tl::enums::auth::LoginToken,
) -> Result<QrLoginStep, ProtocolError> {
    match res {
        tl::enums::auth::LoginToken::Token(t) => {
            let login_url = format_qr_login_url(&t.token);
            Ok(QrLoginStep::Token {
                token: t.token,
                login_url,
                expires_unix: t.expires,
            })
        }
        tl::enums::auth::LoginToken::MigrateTo(m) => Ok(QrLoginStep::MigrateTo {
            dc_id: m.dc_id,
            token: m.token,
        }),
        tl::enums::auth::LoginToken::Success(s) => match s.authorization {
            tl::enums::auth::Authorization::Authorization(auth) => {
                Ok(QrLoginStep::Success(extract_auth_outcome(auth)))
            }
            tl::enums::auth::Authorization::SignUpRequired(_) => Err(ProtocolError::SignUpRequired),
        },
    }
}

fn extract_auth_outcome(auth: tl::types::auth::Authorization) -> AuthOutcome {
    match auth.user {
        tl::enums::User::User(u) => AuthOutcome {
            user_id: u.id,
            username: u.username,
            first_name: u.first_name,
            last_name: u.last_name,
            is_bot: u.bot,
        },
        tl::enums::User::Empty(u) => AuthOutcome {
            user_id: u.id,
            username: None,
            first_name: None,
            last_name: None,
            is_bot: false,
        },
    }
}

/// Formats a `tg://login?token=...` URL from raw token bytes.
pub fn format_qr_login_url(token: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token);
    format!("tg://login?token={b64}")
}
