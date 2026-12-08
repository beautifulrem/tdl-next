use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use grammers_tl_types::{self as tl, Cursor, Deserializable, Identifiable, Serializable};
use num_bigint::BigUint;
use ring::pbkdf2;

use crate::crypto_server::{TEST_DH_PRIME, encode_rpc_error, encode_rpc_result, sha256_bytes};

use super::rpc_dialogs::build_tl_user_with;
use super::state::MockClusterShared;
use super::transport::RpcDispatchOutcome;
use super::types::{MockAuthConfig, MockUserSpec};

pub(super) async fn try_dispatch_auth(
    cid: u32,
    cur: &mut Cursor<'_>,
    dc_id: i32,
    auth_key_id: i64,
    req_msg_id: i64,
    takeout_id: Option<i64>,
    shared: &Arc<MockClusterShared>,
) -> Option<RpcDispatchOutcome> {
    let out = match cid {
        tl::functions::help::GetConfig::CONSTRUCTOR_ID => {
            let non_static = shared.faults.snapshot().await.non_static_dc_options;
            let cfg = build_mock_config(dc_id, shared, non_static);
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &cfg.to_bytes()))
        }
        tl::functions::help::GetCdnConfig::CONSTRUCTOR_ID => {
            let cfg = tl::enums::CdnConfig::Config(tl::types::CdnConfig {
                public_keys: vec![tl::enums::CdnPublicKey::Key(tl::types::CdnPublicKey {
                    dc_id: 203,
                    public_key: shared.cdn_rsa_key.pkcs1_pem.clone(),
                })],
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &cfg.to_bytes()))
        }
        tl::functions::help::GetAppConfig::CONSTRUCTOR_ID => {
            let app_cfg = tl::enums::help::AppConfig::Config(tl::types::help::AppConfig {
                hash: 1,
                config: tl::enums::Jsonvalue::JsonObject(tl::types::JsonObject {
                    value: vec![
                        tl::enums::JsonobjectValue::JsonObjectValue(tl::types::JsonObjectValue {
                            key: "small_queue_max_active_operations_count".to_string(),
                            value: tl::enums::Jsonvalue::JsonNumber(tl::types::JsonNumber {
                                value: 5.0,
                            }),
                        }),
                        tl::enums::JsonobjectValue::JsonObjectValue(tl::types::JsonObjectValue {
                            key: "large_queue_max_active_operations_count".to_string(),
                            value: tl::enums::Jsonvalue::JsonNumber(tl::types::JsonNumber {
                                value: 2.0,
                            }),
                        }),
                    ],
                }),
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &app_cfg.to_bytes()))
        }
        tl::functions::auth::LogOut::CONSTRUCTOR_ID => {
            shared.authorized_key_ids.write().await.remove(&auth_key_id);
            let res = tl::enums::auth::LoggedOut::Out(tl::types::auth::LoggedOut {
                future_auth_token: None,
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::auth::SendCode::CONSTRUCTOR_ID => {
            let _req = decode_tl!(tl::functions::auth::SendCode, cur, req_msg_id);
            let auth_cfg = shared.auth_cfg.read().await.clone();
            if let Some(target_dc) = auth_cfg.phone_migrate_dc
                && target_dc != dc_id
            {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    303,
                    &format!("PHONE_MIGRATE_{target_dc}"),
                )));
            }
            let sent = tl::enums::auth::SentCode::Code(tl::types::auth::SentCode {
                r#type: tl::enums::auth::SentCodeType::App(tl::types::auth::SentCodeTypeApp {
                    length: auth_cfg.expected_phone_code.len() as i32,
                }),
                phone_code_hash: "mock_code_hash".to_string(),
                next_type: None,
                timeout: Some(60),
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &sent.to_bytes()))
        }
        tl::functions::auth::SignIn::CONSTRUCTOR_ID => {
            let req = decode_tl!(tl::functions::auth::SignIn, cur, req_msg_id);
            handle_sign_in(req, auth_key_id, req_msg_id, shared).await
        }
        tl::functions::account::GetPassword::CONSTRUCTOR_ID => {
            handle_get_password(req_msg_id, shared).await
        }
        tl::functions::auth::CheckPassword::CONSTRUCTOR_ID => {
            let req = decode_tl!(tl::functions::auth::CheckPassword, cur, req_msg_id);
            handle_check_password(req, auth_key_id, req_msg_id, shared).await
        }
        tl::functions::auth::ExportLoginToken::CONSTRUCTOR_ID => {
            let _req = decode_tl!(tl::functions::auth::ExportLoginToken, cur, req_msg_id);
            handle_export_login_token(dc_id, auth_key_id, req_msg_id, shared).await
        }
        tl::functions::auth::ImportLoginToken::CONSTRUCTOR_ID => {
            let req = decode_tl!(tl::functions::auth::ImportLoginToken, cur, req_msg_id);
            if req.token != b"mock_qr_migrate_tok" {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "AUTH_TOKEN_EXPIRED",
                )));
            }
            let auth_cfg = shared.auth_cfg.read().await.clone();
            finish_qr_login_token(shared, &auth_cfg, auth_key_id, req_msg_id).await
        }
        tl::functions::auth::ExportAuthorization::CONSTRUCTOR_ID => {
            let req = decode_tl!(tl::functions::auth::ExportAuthorization, cur, req_msg_id);
            let auth_id = 77_000i64 + i64::from(req.dc_id);
            let bytes = format!("exported_auth_for_dc_{}", req.dc_id).into_bytes();
            shared
                .exported_auths
                .lock()
                .await
                .insert(auth_id, bytes.clone());
            let res = tl::enums::auth::ExportedAuthorization::Authorization(
                tl::types::auth::ExportedAuthorization { id: auth_id, bytes },
            );
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::auth::ImportAuthorization::CONSTRUCTOR_ID => {
            let req = decode_tl!(tl::functions::auth::ImportAuthorization, cur, req_msg_id);
            let stored = shared.exported_auths.lock().await.get(&req.id).cloned();
            if stored.as_deref() != Some(req.bytes.as_slice()) {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "AUTH_BYTES_INVALID",
                )));
            }
            shared.authorized_key_ids.write().await.insert(auth_key_id);
            let auth_cfg = shared.auth_cfg.read().await.clone();
            let auth = mock_authorization_with(&auth_cfg);
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &auth.to_bytes()))
        }
        tl::functions::account::InitTakeoutSession::CONSTRUCTOR_ID => {
            if let Some(secs) = shared
                .faults
                .inner
                .lock()
                .await
                .next_takeout_init_delay
                .take()
            {
                return Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    420,
                    &format!("TAKEOUT_INIT_DELAY_{secs}"),
                )));
            }
            let tid = shared.takeout_counter.fetch_add(1, Ordering::Relaxed);
            shared.active_takeouts.write().await.insert(tid);
            shared
                .active_takeout_owners
                .write()
                .await
                .insert(tid, auth_key_id);
            let res = tl::enums::account::Takeout::Takeout(tl::types::account::Takeout { id: tid });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::account::FinishTakeoutSession::CONSTRUCTOR_ID => {
            let _ = tl::functions::account::FinishTakeoutSession::deserialize(cur);
            handle_finish_takeout_session(auth_key_id, takeout_id, req_msg_id, shared).await
        }
        _ => return None,
    };
    Some(out)
}

async fn handle_sign_in(
    req: tl::functions::auth::SignIn,
    auth_key_id: i64,
    req_msg_id: i64,
    shared: &Arc<MockClusterShared>,
) -> RpcDispatchOutcome {
    let auth_cfg = shared.auth_cfg.read().await.clone();
    if req.phone_code_hash != "mock_code_hash" {
        return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "PHONE_CODE_EXPIRED"));
    }
    if req.phone_code.as_deref() != Some(auth_cfg.expected_phone_code.as_str()) {
        return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "PHONE_CODE_INVALID"));
    }
    if auth_cfg.require_2fa {
        return RpcDispatchOutcome::Reply(encode_rpc_error(
            req_msg_id,
            401,
            "SESSION_PASSWORD_NEEDED",
        ));
    }
    shared.authorized_key_ids.write().await.insert(auth_key_id);
    let auth = mock_authorization_with(&auth_cfg);
    RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &auth.to_bytes()))
}

async fn handle_get_password(
    req_msg_id: i64,
    shared: &Arc<MockClusterShared>,
) -> RpcDispatchOutcome {
    let auth_cfg = shared.auth_cfg.read().await.clone();
    let pwd = auth_cfg.srp_password.as_deref().unwrap_or(b"");
    let g_b = srp_compute_g_b(
        pwd,
        &auth_cfg.srp_salt1,
        &auth_cfg.srp_salt2,
        &TEST_DH_PRIME,
        3,
        &auth_cfg.srp_b_secret,
    );
    let algo = tl::enums::PasswordKdfAlgo::Sha256Sha256Pbkdf2Hmacsha512iter100000Sha256ModPow(
        tl::types::PasswordKdfAlgoSha256Sha256Pbkdf2Hmacsha512iter100000Sha256ModPow {
            salt1: auth_cfg.srp_salt1.clone(),
            salt2: auth_cfg.srp_salt2.clone(),
            g: 3,
            p: TEST_DH_PRIME.to_vec(),
        },
    );
    let resp = tl::enums::account::Password::Password(tl::types::account::Password {
        has_recovery: false,
        has_secure_values: false,
        has_password: true,
        current_algo: Some(algo.clone()),
        srp_b: Some(g_b),
        srp_id: Some(auth_cfg.srp_id),
        hint: auth_cfg.srp_hint.clone(),
        email_unconfirmed_pattern: None,
        new_algo: algo,
        new_secure_algo: tl::enums::SecurePasswordKdfAlgo::Unknown,
        secure_random: vec![0x33u8; 256],
        pending_reset_date: None,
        login_email_pattern: None,
    });
    RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &resp.to_bytes()))
}

async fn handle_check_password(
    req: tl::functions::auth::CheckPassword,
    auth_key_id: i64,
    req_msg_id: i64,
    shared: &Arc<MockClusterShared>,
) -> RpcDispatchOutcome {
    let auth_cfg = shared.auth_cfg.read().await.clone();
    let tl::enums::InputCheckPasswordSrp::Srp(srp) = req.password else {
        return RpcDispatchOutcome::Reply(encode_rpc_error(
            req_msg_id,
            400,
            "PASSWORD_HASH_INVALID",
        ));
    };
    let valid = if let Some(pwd) = auth_cfg.srp_password.as_deref() {
        srp.srp_id == auth_cfg.srp_id
            && srp_verify_m1(
                pwd,
                &auth_cfg.srp_salt1,
                &auth_cfg.srp_salt2,
                &TEST_DH_PRIME,
                3,
                &auth_cfg.srp_b_secret,
                &srp.a,
                &srp.m1,
            )
    } else {
        srp.srp_id == auth_cfg.srp_id && !srp.a.is_empty() && !srp.m1.is_empty()
    };
    if !valid {
        return RpcDispatchOutcome::Reply(encode_rpc_error(
            req_msg_id,
            400,
            "PASSWORD_HASH_INVALID",
        ));
    }
    shared.authorized_key_ids.write().await.insert(auth_key_id);
    let auth = mock_authorization_with(&auth_cfg);
    RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &auth.to_bytes()))
}

async fn handle_export_login_token(
    dc_id: i32,
    auth_key_id: i64,
    req_msg_id: i64,
    shared: &Arc<MockClusterShared>,
) -> RpcDispatchOutcome {
    let auth_cfg = shared.auth_cfg.read().await.clone();
    let poll_idx = shared.qr_poll_counts.fetch_add(1, Ordering::AcqRel);
    if poll_idx < auth_cfg.qr_polls_before_success {
        let res = tl::enums::auth::LoginToken::Token(tl::types::auth::LoginToken {
            expires: 1_900_000_000,
            token: b"mock_qr_token_bytes".to_vec(),
        });
        return RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()));
    }
    if let Some(target_dc) = auth_cfg.qr_migrate_dc
        && target_dc != dc_id
    {
        let res = tl::enums::auth::LoginToken::MigrateTo(tl::types::auth::LoginTokenMigrateTo {
            dc_id: target_dc,
            token: b"mock_qr_migrate_tok".to_vec(),
        });
        return RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()));
    }
    finish_qr_login_token(shared, &auth_cfg, auth_key_id, req_msg_id).await
}

async fn handle_finish_takeout_session(
    auth_key_id: i64,
    takeout_id: Option<i64>,
    req_msg_id: i64,
    shared: &Arc<MockClusterShared>,
) -> RpcDispatchOutcome {
    if let Some(tid) = takeout_id {
        shared.active_takeouts.write().await.remove(&tid);
        shared.active_takeout_owners.write().await.remove(&tid);
    } else {
        let mut owners = shared.active_takeout_owners.write().await;
        let owned: Vec<i64> = owners
            .iter()
            .filter_map(|(&tid, &owner)| (owner == auth_key_id).then_some(tid))
            .collect();
        let mut active = shared.active_takeouts.write().await;
        if owned.is_empty() {
            active.clear();
            owners.clear();
        } else {
            for tid in owned {
                active.remove(&tid);
                owners.remove(&tid);
            }
        }
    }
    RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &true.to_bytes()))
}

fn build_mock_config(
    this_dc: i32,
    shared: &MockClusterShared,
    non_static: bool,
) -> tl::enums::Config {
    let dc_opt = |id: i32, addr: SocketAddr, media_only: bool, cdn: bool| {
        tl::enums::DcOption::Option(tl::types::DcOption {
            ipv6: false,
            media_only,
            tcpo_only: false,
            cdn,
            r#static: !non_static && !media_only && !cdn,
            this_port_only: false,
            id,
            ip_address: addr.ip().to_string(),
            port: i32::from(addr.port()),
            secret: None,
        })
    };

    tl::enums::Config::Config(tl::types::Config {
        default_p2p_contacts: false,
        preload_featured_stickers: false,
        revoke_pm_inbox: false,
        blocked_mode: false,
        force_try_ipv6: false,
        date: 1_700_000_000,
        expires: 1_700_086_400,
        test_mode: true,
        this_dc,
        dc_options: vec![
            dc_opt(1, shared.dc1_addr, false, false),
            dc_opt(1, shared.dc1_media_addr, true, false),
            dc_opt(2, shared.dc2_addr, false, false),
            dc_opt(2, shared.dc2_media_addr, true, false),
            dc_opt(4, shared.dc4_addr, false, false),
            dc_opt(4, shared.dc4_media_addr, true, false),
            dc_opt(203, shared.cdn203_addr, false, true),
        ],
        dc_txt_domain_name: "mock.tdl.local".to_string(),
        chat_size_max: 200,
        megagroup_size_max: 200_000,
        forwarded_count_max: 100,
        online_update_period_ms: 210_000,
        offline_blur_timeout_ms: 5_000,
        offline_idle_timeout_ms: 30_000,
        online_cloud_timeout_ms: 300_000,
        notify_cloud_delay_ms: 30_000,
        notify_default_delay_ms: 1_500,
        push_chat_period_ms: 60_000,
        push_chat_limit: 2,
        edit_time_limit: 172_800,
        revoke_time_limit: 2_147_483_647,
        revoke_pm_time_limit: 2_147_483_647,
        rating_e_decay: 2_419_200,
        stickers_recent_limit: 200,
        channels_read_media_period: 604_800,
        tmp_sessions: None,
        call_receive_timeout_ms: 20_000,
        call_ring_timeout_ms: 90_000,
        call_connect_timeout_ms: 30_000,
        call_packet_timeout_ms: 10_000,
        me_url_prefix: "https://t.me/".to_string(),
        autoupdate_url_prefix: None,
        gif_search_username: None,
        venue_search_username: None,
        img_search_username: None,
        static_maps_provider: None,
        caption_length_max: 1024,
        message_length_max: 4096,
        webfile_dc_id: 2,
        suggested_lang_code: None,
        lang_pack_version: None,
        base_lang_pack_version: None,
        reactions_default: None,
        autologin_token: None,
    })
}

pub(super) fn mock_authorization_with(cfg: &MockAuthConfig) -> tl::enums::auth::Authorization {
    let spec = MockUserSpec {
        id: cfg.user_id,
        access_hash: 999_999,
        username: cfg.username.clone(),
        first_name: cfg.first_name.clone(),
        last_name: cfg.last_name.clone(),
        phone: cfg.phone.clone(),
        photo_id: None,
    };
    tl::enums::auth::Authorization::Authorization(tl::types::auth::Authorization {
        setup_password_required: false,
        otherwise_relogin_days: None,
        tmp_sessions: None,
        future_auth_token: None,
        user: build_tl_user_with(&spec, true, false),
    })
}

fn srp_sha256(parts: &[&[u8]]) -> [u8; 32] {
    sha256_bytes(parts)
}

fn srp_pad256(data: &[u8]) -> [u8; 256] {
    let mut out = [0u8; 256];
    let len = data.len().min(256);
    out[256 - len..].copy_from_slice(&data[data.len() - len..]);
    out
}

fn srp_sh(data: &[u8], salt: &[u8]) -> [u8; 32] {
    srp_sha256(&[salt, data, salt])
}

fn srp_ph2(password: &[u8], salt1: &[u8], salt2: &[u8]) -> [u8; 32] {
    let h1 = srp_sh(&srp_sh(password, salt1), salt2);
    let mut dk = [0u8; 64];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA512,
        NonZeroU32::new(100_000).expect("non-zero iterations"),
        salt1,
        &h1,
        &mut dk,
    );
    srp_sh(&dk, salt2)
}

fn srp_compute_g_b_from_v(
    p_bytes: &[u8],
    p: &BigUint,
    g: &BigUint,
    g_pad: &[u8; 256],
    v: &BigUint,
    b: &BigUint,
) -> [u8; 256] {
    let k = BigUint::from_bytes_be(&srp_sha256(&[p_bytes, g_pad]));
    let g_b = (k * v + g.modpow(b, p)) % p;
    srp_pad256(&g_b.to_bytes_be())
}

fn srp_compute_g_b(
    password: &[u8],
    salt1: &[u8],
    salt2: &[u8],
    p_bytes: &[u8],
    g_val: u32,
    b_secret: &[u8],
) -> Vec<u8> {
    let p = BigUint::from_bytes_be(p_bytes);
    let g = BigUint::from(g_val);
    let g_pad = srp_pad256(&[g_val as u8]);
    let x = BigUint::from_bytes_be(&srp_ph2(password, salt1, salt2));
    let v = g.modpow(&x, &p);
    let b = BigUint::from_bytes_be(b_secret);
    srp_compute_g_b_from_v(p_bytes, &p, &g, &g_pad, &v, &b).to_vec()
}

#[expect(
    clippy::too_many_arguments,
    reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
)]
fn srp_verify_m1(
    password: &[u8],
    salt1: &[u8],
    salt2: &[u8],
    p_bytes: &[u8],
    g_val: u32,
    b_secret: &[u8],
    a_bytes: &[u8],
    m1_bytes: &[u8],
) -> bool {
    if a_bytes.is_empty() || a_bytes.len() > 256 || m1_bytes.len() != 32 {
        return false;
    }
    let p = BigUint::from_bytes_be(p_bytes);
    let a_big = BigUint::from_bytes_be(a_bytes);
    if a_big == BigUint::from(0u32) || a_big >= p {
        return false;
    }

    let g = BigUint::from(g_val);
    let g_pad = srp_pad256(&[g_val as u8]);
    let g_a_pad = srp_pad256(a_bytes);
    let x = BigUint::from_bytes_be(&srp_ph2(password, salt1, salt2));
    let v = g.modpow(&x, &p);
    let b = BigUint::from_bytes_be(b_secret);
    let g_b_pad = srp_compute_g_b_from_v(p_bytes, &p, &g, &g_pad, &v, &b);

    let u = BigUint::from_bytes_be(&srp_sha256(&[&g_a_pad, &g_b_pad]));
    let base = (a_big * v.modpow(&u, &p)) % &p;
    let s_b = base.modpow(&b, &p);
    let k_b = srp_sha256(&[&srp_pad256(&s_b.to_bytes_be())]);

    let h_p = srp_sha256(&[p_bytes]);
    let h_g = srp_sha256(&[&g_pad]);
    let mut p_xor_g = [0u8; 32];
    for (i, out) in p_xor_g.iter_mut().enumerate() {
        *out = h_p[i] ^ h_g[i];
    }
    let h_s1 = srp_sha256(&[salt1]);
    let h_s2 = srp_sha256(&[salt2]);
    let expected_m1 = srp_sha256(&[&p_xor_g, &h_s1, &h_s2, &g_a_pad, &g_b_pad, &k_b]);

    tdl_protocol::constant_time_eq(&expected_m1, m1_bytes)
}

async fn finish_qr_login_token(
    shared: &Arc<MockClusterShared>,
    auth_cfg: &MockAuthConfig,
    auth_key_id: i64,
    req_msg_id: i64,
) -> RpcDispatchOutcome {
    if auth_cfg.qr_requires_2fa
        && !shared
            .authorized_key_ids
            .read()
            .await
            .contains(&auth_key_id)
    {
        return RpcDispatchOutcome::Reply(encode_rpc_error(
            req_msg_id,
            401,
            "SESSION_PASSWORD_NEEDED",
        ));
    }
    shared.authorized_key_ids.write().await.insert(auth_key_id);
    let res = tl::enums::auth::LoginToken::Success(tl::types::auth::LoginTokenSuccess {
        authorization: mock_authorization_with(auth_cfg),
    });
    RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
}
