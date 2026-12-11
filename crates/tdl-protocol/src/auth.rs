use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use grammers_crypto::check_dh_prime;
use grammers_crypto::two_factor_auth::calculate_2fa;
use grammers_mtsender::InvocationError;
use grammers_tl_types as tl;
use num_bigint::BigUint;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::cdn::{RsaPublicKeyEntry, ensure_dc_auth_key};
use crate::error::ProtocolError;
use crate::grammers_backend::{MainHandle, invoke_dc_raw_with_timeout, invoke_dc_with_timeout};
use crate::session::TdlSession;
use crate::timeout::with_timeout;

/// Token returned by `request_login_code` to complete phone/code sign-in.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeToken {
    pub phone: String,
    pub phone_code_hash: String,
}

impl fmt::Debug for CodeToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodeToken")
            .field("phone", &self.phone)
            .field("phone_code_hash", &"[REDACTED]")
            .finish()
    }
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
#[derive(Clone, PartialEq, Eq)]
pub enum QrLoginStep {
    /// Display `login_url` (`tg://login?token=...`) as a QR code until `expires_unix`.
    Token {
        login_url: Zeroizing<String>,
        expires_unix: i32,
    },
    /// Token was scanned on another DC; call `import_login_token` on `dc_id`.
    MigrateTo {
        dc_id: i32,
        token: Zeroizing<Vec<u8>>,
    },
    /// QR login completed.
    Success(AuthOutcome),
}

impl fmt::Debug for QrLoginStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Token { expires_unix, .. } => f
                .debug_struct("QrLoginStep::Token")
                .field("login_url", &"[REDACTED]")
                .field("expires_unix", expires_unix)
                .finish(),
            Self::MigrateTo { dc_id, .. } => f
                .debug_struct("QrLoginStep::MigrateTo")
                .field("dc_id", dc_id)
                .field("token", &"[REDACTED]")
                .finish(),
            Self::Success(outcome) => f
                .debug_tuple("QrLoginStep::Success")
                .field(outcome)
                .finish(),
        }
    }
}

pub(crate) struct AuthPreauthContext<'a> {
    pub(crate) proxy_url: Option<&'a str>,
    pub(crate) test_dc_key: Option<&'a Arc<RsaPublicKeyEntry>>,
    pub(crate) use_ipv6: bool,
    pub(crate) reconnect_timeout: Option<Duration>,
}

async fn migrate_home_dc(
    handle: &MainHandle,
    session: &TdlSession,
    old_dc: i32,
    new_dc: i32,
    disconnect_old: bool,
    preauth: AuthPreauthContext<'_>,
) -> Result<(), ProtocolError> {
    if new_dc <= 0 {
        return Err(ProtocolError::ProtocolViolation(format!(
            "cannot migrate home DC to non-positive DC id {new_dc}"
        )));
    }
    if !session.has_dc_endpoint(new_dc, preauth.use_ipv6)
        && let Ok(tl::enums::Config::Config(cfg)) = invoke_dc_raw_with_timeout(
            handle,
            old_dc,
            &tl::functions::help::GetConfig {},
            preauth.reconnect_timeout,
        )
        .await
    {
        session.absorb_tl_config(&cfg);
    }
    if !session.has_dc_endpoint(new_dc, preauth.use_ipv6) {
        return Err(ProtocolError::NotFound(format!(
            "no endpoint for DC {new_dc}"
        )));
    }
    if disconnect_old && new_dc != old_dc {
        handle.disconnect_from_dc(old_dc).await;
    }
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
    Ok(())
}

pub(crate) async fn request_login_code_rpc(
    handle: &MainHandle,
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
                let new_dc = rpc
                    .value
                    .and_then(|v| i32::try_from(v).ok())
                    .filter(|&dc| dc > 0)
                    .ok_or_else(|| {
                        ProtocolError::ProtocolViolation(
                            "PHONE_MIGRATE without valid positive DC id".to_string(),
                        )
                    })?;
                let timeout = preauth.reconnect_timeout;
                migrate_home_dc(handle, session, home_dc, new_dc, true, preauth).await?;
                invoke_dc_with_timeout(handle, new_dc, &req, timeout).await?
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
    handle: &MainHandle,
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

    match invoke_dc_with_timeout(handle, home_dc, &req, reconnect_timeout).await? {
        tl::enums::auth::Authorization::Authorization(auth) => Ok(extract_auth_outcome(auth)),
        tl::enums::auth::Authorization::SignUpRequired(_) => Err(ProtocolError::SignUpRequired),
    }
}

pub(crate) async fn fetch_password_challenge(
    handle: &MainHandle,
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

async fn compute_srp_if_valid(
    pwd: &tl::types::account::Password,
    password: &[u8],
    reconnect_timeout: Option<Duration>,
) -> Result<Option<(i64, Vec<u8>, Vec<u8>)>, ProtocolError> {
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

    let (s1, s2, p, g, g_b) = (s1.clone(), s2.clone(), p.clone(), *g, g_b.clone());
    if !(2..=7).contains(&g) || p.len() != 256 || g_b.is_empty() || g_b.len() > 256 {
        return Ok(None);
    }
    let p_big = BigUint::from_bytes_be(&p);
    let g_b_big = BigUint::from_bytes_be(&g_b);
    if p_big.bits() != 2048 || g_b_big == BigUint::from(0u32) || g_b_big >= p_big {
        return Ok(None);
    }

    // Per Telegram SRP spec, client ephemeral `a` must come from client CSPRNG;
    // server `secure_random` may only be mixed in as optional extra entropy.
    let mut client_a = Zeroizing::new([0u8; 256]);
    getrandom::fill(client_a.as_mut()).map_err(|e| {
        ProtocolError::ProtocolViolation(format!("failed to generate 2FA SRP randomness: {e}"))
    })?;
    for (dst, &src) in client_a.iter_mut().zip(pwd.secure_random.iter()) {
        *dst ^= src;
    }

    let pw_owned = Zeroizing::new(password.to_vec());
    let task = tokio::task::spawn_blocking(move || {
        if !check_dh_prime(&p_big, g).unwrap_or(false) {
            return None;
        }
        let (m1, g_a) = calculate_2fa(
            &s1,
            &s2,
            &p,
            &g,
            g_b,
            client_a.as_slice().to_vec(),
            &pw_owned,
        );
        Some((srp_id, g_a.to_vec(), m1.to_vec()))
    });
    with_timeout(reconnect_timeout, task)
        .await
        .map_err(|dur| {
            ProtocolError::TransientDisconnect(format!(
                "2FA SRP computation timed out after {dur:?}"
            ))
        })?
        .map_err(|e| ProtocolError::ProtocolViolation(format!("2FA SRP task panicked: {e}")))
}

pub(crate) async fn check_password_rpc(
    handle: &MainHandle,
    session: &TdlSession,
    challenge: &PasswordChallenge,
    password: &[u8],
    reconnect_timeout: Option<Duration>,
) -> Result<AuthOutcome, ProtocolError> {
    let home_dc = session.home_dc_id();
    let mut pwd = (*challenge.password_tl).clone();

    let (mut srp_id, mut a, mut m1) =
        match compute_srp_if_valid(&pwd, password, reconnect_timeout).await? {
            Some(srp) => srp,
            None => {
                pwd = *fetch_password_challenge(handle, home_dc, reconnect_timeout)
                    .await?
                    .password_tl;
                compute_srp_if_valid(&pwd, password, reconnect_timeout)
                    .await?
                    .ok_or_else(|| {
                        ProtocolError::ProtocolViolation(
                            "invalid 2FA DH parameters from server".to_string(),
                        )
                    })?
            }
        };

    for attempt in 0..2 {
        let req = tl::functions::auth::CheckPassword {
            password: tl::enums::InputCheckPasswordSrp::Srp(tl::types::InputCheckPasswordSrp {
                srp_id,
                a,
                m1,
            }),
        };

        match invoke_dc_raw_with_timeout(handle, home_dc, &req, reconnect_timeout).await {
            Ok(tl::enums::auth::Authorization::Authorization(auth)) => {
                return Ok(extract_auth_outcome(auth));
            }
            Ok(tl::enums::auth::Authorization::SignUpRequired(_)) => {
                return Err(ProtocolError::SignUpRequired);
            }
            Err(err) if err.is("PASSWORD_HASH_INVALID") => {
                return Err(ProtocolError::InvalidPassword {
                    hint: pwd.hint.clone(),
                });
            }
            Err(err)
                if attempt == 0 && (err.is("SRP_ID_INVALID") || err.is("SRP_PASSWORD_CHANGED")) =>
            {
                pwd = *fetch_password_challenge(handle, home_dc, reconnect_timeout)
                    .await?
                    .password_tl;
                (srp_id, a, m1) = compute_srp_if_valid(&pwd, password, reconnect_timeout)
                    .await?
                    .ok_or_else(|| {
                        ProtocolError::ProtocolViolation(
                            "invalid 2FA DH parameters from server".to_string(),
                        )
                    })?;
            }
            Err(err) => return Err(ProtocolError::from_invocation_error(err)),
        }
    }

    unreachable!("check_password_rpc loop always returns within two attempts")
}

pub(crate) async fn export_login_token_rpc(
    handle: &MainHandle,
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
    map_login_token(res)
}

pub(crate) async fn import_login_token_rpc(
    handle: &MainHandle,
    session: &TdlSession,
    dc_id: i32,
    token: &[u8],
    preauth: AuthPreauthContext<'_>,
) -> Result<QrLoginStep, ProtocolError> {
    let old_home_dc = session.home_dc_id();
    let timeout = preauth.reconnect_timeout;
    migrate_home_dc(handle, session, old_home_dc, dc_id, false, preauth).await?;
    let req = tl::functions::auth::ImportLoginToken {
        token: token.to_vec(),
    };
    let res = invoke_dc_with_timeout(handle, dc_id, &req, timeout).await?;
    map_login_token(res)
}

fn map_login_token(res: tl::enums::auth::LoginToken) -> Result<QrLoginStep, ProtocolError> {
    match res {
        tl::enums::auth::LoginToken::Token(t) => {
            let token = Zeroizing::new(t.token);
            let login_url = format_qr_login_url(&token);
            Ok(QrLoginStep::Token {
                login_url,
                expires_unix: t.expires,
            })
        }
        tl::enums::auth::LoginToken::MigrateTo(m) => {
            if m.dc_id <= 0 {
                return Err(ProtocolError::ProtocolViolation(format!(
                    "loginTokenMigrateTo returned non-positive DC id {}",
                    m.dc_id
                )));
            }
            Ok(QrLoginStep::MigrateTo {
                dc_id: m.dc_id,
                token: Zeroizing::new(m.token),
            })
        }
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
fn format_qr_login_url(token: &[u8]) -> Zeroizing<String> {
    let b64 = Zeroizing::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token));
    Zeroizing::new(format!("tg://login?token={}", b64.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_password(g: i32, p: Vec<u8>, srp_b: Vec<u8>) -> tl::types::account::Password {
        tl::types::account::Password {
            has_recovery: false,
            has_secure_values: false,
            has_password: true,
            current_algo: Some(
                tl::enums::PasswordKdfAlgo::Sha256Sha256Pbkdf2Hmacsha512iter100000Sha256ModPow(
                    tl::types::PasswordKdfAlgoSha256Sha256Pbkdf2Hmacsha512iter100000Sha256ModPow {
                        salt1: vec![1; 8],
                        salt2: vec![2; 8],
                        g,
                        p,
                    },
                ),
            ),
            srp_id: Some(42),
            srp_b: Some(srp_b),
            secure_random: vec![0xaa; 32],
            hint: None,
            email_unconfirmed_pattern: None,
            new_algo: tl::enums::PasswordKdfAlgo::Unknown,
            new_secure_algo: tl::enums::SecurePasswordKdfAlgo::Unknown,
            pending_reset_date: None,
            login_email_pattern: None,
        }
    }

    #[tokio::test]
    async fn compute_srp_rejects_malformed_params_without_panicking() {
        let p = vec![0x80; 256];
        for (g, srp_b) in [
            (1, vec![1; 256]),
            (99, vec![1; 256]),
            (3, vec![1; 257]),
            (3, vec![0; 256]),
            (3, p.clone()),
        ] {
            let pwd = sample_password(g, p.clone(), srp_b);
            assert!(
                compute_srp_if_valid(&pwd, b"pw", None)
                    .await
                    .expect("must not error")
                    .is_none(),
                "g={g} must return None instead of panicking"
            );
        }

        // Zero-padded 256-byte small safe prime (47 = 2*23 + 1, g = 3) must be rejected.
        let mut small_safe_prime = vec![0u8; 256];
        small_safe_prime[255] = 47;
        let mut small_gb = vec![0u8; 256];
        small_gb[255] = 5;
        let pwd = sample_password(3, small_safe_prime, small_gb);
        assert!(
            compute_srp_if_valid(&pwd, b"pw", None)
                .await
                .expect("must not error")
                .is_none(),
            "small zero-padded prime must fail 2048-bit check"
        );
    }

    #[test]
    fn debug_redacts_qr_login_and_code_token_secrets() {
        let code_tok = CodeToken {
            phone: "+15550001234".to_string(),
            phone_code_hash: "super-secret-phone-hash".to_string(),
        };
        let code_dbg = format!("{code_tok:?}");
        assert!(!code_dbg.contains("super-secret-phone-hash"), "{code_dbg}");

        let qr_tok = QrLoginStep::Token {
            login_url: Zeroizing::new("tg://login?token=secret_qr_token".to_string()),
            expires_unix: 1234,
        };
        let qr_dbg = format!("{qr_tok:?}");
        assert!(!qr_dbg.contains("secret_qr"), "{qr_dbg}");

        let migrate = QrLoginStep::MigrateTo {
            dc_id: 4,
            token: Zeroizing::new(b"migrate_secret".to_vec()),
        };
        let mig_dbg = format!("{migrate:?}");
        assert!(!mig_dbg.contains("migrate_secret"), "{mig_dbg}");
    }

    #[test]
    fn map_login_token_rejects_non_positive_migration_dc() {
        for bad_dc in [0, -1, i32::MIN] {
            let res = map_login_token(tl::enums::auth::LoginToken::MigrateTo(
                tl::types::auth::LoginTokenMigrateTo {
                    dc_id: bad_dc,
                    token: b"tok".to_vec(),
                },
            ));
            assert!(
                matches!(res, Err(ProtocolError::ProtocolViolation(_))),
                "dc_id={bad_dc} must fail with ProtocolViolation, got {res:?}"
            );
        }
    }

    #[tokio::test]
    async fn migrate_home_dc_rejects_invalid_and_unconfigured_dc_without_mutating_home_dc() {
        let session = Arc::new(TdlSession::new(2));
        let pool = grammers_mtsender::SenderPool::new(Arc::new(session.adapter()), 2040);
        let thin = pool.handle.thin.clone();
        drop(pool);
        let handle = MainHandle::for_test(
            thin,
            Arc::clone(&session),
            crate::grammers_backend::BackendConfig::default(),
        );
        let preauth = || AuthPreauthContext {
            proxy_url: None,
            test_dc_key: None,
            use_ipv6: false,
            reconnect_timeout: Some(Duration::from_millis(50)),
        };

        for bad_dc in [0, -2] {
            let err = migrate_home_dc(&handle, &session, 2, bad_dc, true, preauth())
                .await
                .expect_err("non-positive DC must be rejected");
            assert!(
                matches!(err, ProtocolError::ProtocolViolation(_)),
                "dc={bad_dc} got {err:?}"
            );
            assert_eq!(session.home_dc_id(), 2);
        }

        let err = migrate_home_dc(&handle, &session, 2, 99, true, preauth())
            .await
            .expect_err("unconfigured DC must be rejected");
        assert!(matches!(err, ProtocolError::NotFound(_)), "got {err:?}");
        assert_eq!(session.home_dc_id(), 2);

        // An IPv6-only DC endpoint must also be rejected when `use_ipv6 == false` without
        // mutating `home_dc`.
        let v6_only: std::net::SocketAddr = "[2001:db8::9]:443".parse().expect("v6 addr");
        session.set_dc_endpoint(9, v6_only, None, false, false);
        assert!(!session.has_dc_endpoint(9, false));
        assert!(session.has_dc_endpoint(9, true));
        let err = migrate_home_dc(&handle, &session, 2, 9, true, preauth())
            .await
            .expect_err("IPv6-only DC must be rejected when use_ipv6=false");
        assert!(matches!(err, ProtocolError::NotFound(_)), "got {err:?}");
        assert_eq!(session.home_dc_id(), 2);
    }
}
