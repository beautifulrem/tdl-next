use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use grammers_crypto::{AuthKey, check_dh_prime, factorize, rsa};
use grammers_mtproto::{mtp, transport};
use grammers_mtsender::{Sender, ServerAddr};
use grammers_tl_types::{self as tl, Cursor, Deserializable, Serializable};
use num_bigint::BigUint;
use sha1::{Digest as _, Sha1};
use zeroize::Zeroizing;

use super::make_server_addr;
use crate::error::ProtocolError;
use crate::timeout::{capped, with_timeout};
use crate::{aes_ige_decrypt, aes_ige_encrypt, constant_time_eq};

/// Parsed RSA public key (for CDN DCs or test DC pre-auth).
pub(crate) struct RsaPublicKeyEntry {
    pub(crate) fingerprint: i64,
    pub(crate) key: rsa::Key,
}

impl std::fmt::Debug for RsaPublicKeyEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RsaPublicKeyEntry")
            .field("fingerprint", &self.fingerprint)
            .finish()
    }
}

impl RsaPublicKeyEntry {
    /// Parses a PKCS#1 (`BEGIN RSA PUBLIC KEY`) or SPKI (`BEGIN PUBLIC KEY`) PEM RSA key
    /// and computes its Telegram 64-bit RSA key fingerprint.
    pub(crate) fn from_pem(pem: &str) -> Result<Self, ProtocolError> {
        let der = decode_pem_der(pem)?;
        let (n_bytes, e_bytes) = parse_rsa_der(&der)?;
        let n_big = BigUint::from_bytes_be(&n_bytes);
        let e_big = BigUint::from_bytes_be(&e_bytes);
        let key =
            rsa::Key::new(&n_big.to_str_radix(10), &e_big.to_str_radix(10)).ok_or_else(|| {
                ProtocolError::ProtocolViolation("invalid RSA modulus/exponent".to_string())
            })?;
        let fingerprint = compute_rsa_fingerprint(&n_bytes, &e_bytes);
        Ok(Self { fingerprint, key })
    }
}

/// Computes Telegram's RSA public key fingerprint:
/// `lower_64_bits_le(SHA1(tl_bytes(n) || tl_bytes(e)))`.
pub fn compute_rsa_fingerprint(n_be: &[u8], e_be: &[u8]) -> i64 {
    let n_trimmed = trim_leading_zeros(n_be);
    let e_trimmed = trim_leading_zeros(e_be);
    let mut encoded = Vec::with_capacity(n_trimmed.len() + e_trimmed.len() + 16);
    n_trimmed
        .to_vec()
        .serialize(&mut |b| encoded.extend_from_slice(b));
    e_trimmed
        .to_vec()
        .serialize(&mut |b| encoded.extend_from_slice(b));
    let digest = Sha1::digest(&encoded);
    let mut tail = [0u8; 8];
    tail.copy_from_slice(&digest[12..20]);
    i64::from_le_bytes(tail)
}

fn trim_leading_zeros(bytes: &[u8]) -> &[u8] {
    let idx = bytes
        .iter()
        .position(|&b| b != 0)
        .unwrap_or(bytes.len().saturating_sub(1));
    &bytes[idx..]
}

fn decode_pem_der(pem: &str) -> Result<Vec<u8>, ProtocolError> {
    let mut b64 = String::new();
    let mut inside = false;
    for line in pem.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("-----BEGIN ") {
            inside = true;
            continue;
        }
        if trimmed.starts_with("-----END ") {
            break;
        }
        if inside {
            b64.push_str(trimmed);
        }
    }
    if b64.is_empty() {
        return Err(ProtocolError::ProtocolViolation(
            "empty CDN RSA PEM key".to_string(),
        ));
    }
    base64::engine::general_purpose::STANDARD
        .decode(b64.as_bytes())
        .map_err(|e| ProtocolError::ProtocolViolation(format!("invalid PEM base64: {e}")))
}

fn parse_rsa_der(der: &[u8]) -> Result<(Vec<u8>, Vec<u8>), ProtocolError> {
    let outer = read_der_tlv(der, 0x30)?;
    if outer.first() == Some(&0x02) {
        return parse_pkcs1_seq(outer);
    }
    let (_alg_bytes, rest) = split_der_tlv(outer, 0x30)?;
    let (bit_string, _) = split_der_tlv(rest, 0x03)?;
    if bit_string.is_empty() || bit_string[0] != 0x00 {
        return Err(ProtocolError::ProtocolViolation(
            "invalid SPKI BIT STRING padding".to_string(),
        ));
    }
    let inner_seq = read_der_tlv(&bit_string[1..], 0x30)?;
    parse_pkcs1_seq(inner_seq)
}

fn parse_pkcs1_seq(seq_body: &[u8]) -> Result<(Vec<u8>, Vec<u8>), ProtocolError> {
    let (n, rest) = split_der_tlv(seq_body, 0x02)?;
    let (e, _) = split_der_tlv(rest, 0x02)?;
    Ok((
        trim_leading_zeros(n).to_vec(),
        trim_leading_zeros(e).to_vec(),
    ))
}

fn read_der_tlv(input: &[u8], expected_tag: u8) -> Result<&[u8], ProtocolError> {
    let (val, rest) = split_der_tlv(input, expected_tag)?;
    if !rest.is_empty() {
        return Err(ProtocolError::ProtocolViolation(
            "trailing DER bytes".to_string(),
        ));
    }
    Ok(val)
}

fn split_der_tlv(input: &[u8], expected_tag: u8) -> Result<(&[u8], &[u8]), ProtocolError> {
    if input.len() < 2 {
        return Err(ProtocolError::ProtocolViolation(
            "truncated DER".to_string(),
        ));
    }
    if input[0] != expected_tag {
        return Err(ProtocolError::ProtocolViolation(format!(
            "unexpected DER tag 0x{:02x}, expected 0x{:02x}",
            input[0], expected_tag
        )));
    }
    let first_len = input[1];
    let (len, header_len) = if first_len & 0x80 == 0 {
        (first_len as usize, 2usize)
    } else {
        let len_bytes = (first_len & 0x7f) as usize;
        if len_bytes == 0 || len_bytes > 4 || input.len() < 2 + len_bytes {
            return Err(ProtocolError::ProtocolViolation(
                "invalid DER length".to_string(),
            ));
        }
        let mut val = 0usize;
        for &b in &input[2..2 + len_bytes] {
            val = (val << 8) | (b as usize);
        }
        (val, 2 + len_bytes)
    };
    let end = header_len
        .checked_add(len)
        .ok_or_else(|| ProtocolError::ProtocolViolation("DER length overflow".to_string()))?;
    if input.len() < end {
        return Err(ProtocolError::ProtocolViolation(
            "truncated DER value".to_string(),
        ));
    }
    Ok((&input[header_len..end], &input[end..]))
}

/// Ensures `session` has a 256-byte `auth_key` for `dc_id` using explicit test RSA pre-auth
/// when `test_dc_key` is configured.
pub(crate) async fn ensure_dc_auth_key(
    session: &crate::session::TdlSession,
    dc_id: i32,
    addr_override: Option<SocketAddr>,
    proxy_url: Option<&str>,
    test_dc_key: Option<&Arc<RsaPublicKeyEntry>>,
    use_ipv6: bool,
    timeout: Option<Duration>,
) -> Result<(), ProtocolError> {
    let Some(key) = test_dc_key else {
        return Ok(());
    };
    if session.auth_key(dc_id).is_some() {
        return Ok(());
    }
    let table = session.dc_endpoint_table();
    let target = addr_override
        .or_else(|| table.primary_addr(dc_id, use_ipv6))
        .or_else(|| table.preferred_media_addr(dc_id, use_ipv6).map(|(a, _)| a))
        .ok_or_else(|| ProtocolError::NotFound(format!("no endpoint for DC {dc_id}")))?;
    let auth_key = generate_auth_key_with_rsa(
        make_server_addr(target, proxy_url),
        &[Arc::clone(key)],
        timeout,
    )
    .await?;
    session.set_auth_key(dc_id, *auth_key);
    Ok(())
}

/// Built-in official Telegram RSA public keys (production + test) for `media_only` DH handshakes.
fn builtin_telegram_rsa_keys() -> &'static [Arc<RsaPublicKeyEntry>] {
    static KEYS: OnceLock<Vec<Arc<RsaPublicKeyEntry>>> = OnceLock::new();
    KEYS.get_or_init(|| {
        let mut out = Vec::with_capacity(2);
        if let Some(prod) = rsa::Key::new(
            "29379598170669337022986177149456128565388431120058863768162556424047512191330847455146576344487764408661701890505066208632169112269581063774293102577308490531282748465986139880977280302242772832972539403531316010870401287642763009136156734339538042419388722777357134487746169093539093850251243897188928735903389451772730245253062963384108812842079887538976360465290946139638691491496062099570836476454855996319192747663615955633778034897140982517446405334423701359108810182097749467210509584293428076654573384828809574217079944388301239431309115013843331317877374435868468779972014486325557807783825502498215169806323",
            "65537",
        ) {
            out.push(Arc::new(RsaPublicKeyEntry {
                fingerprint: -3_414_540_481_677_951_611,
                key: prod,
            }));
        }
        if let Some(test) = rsa::Key::new(
            "25342889448840415564971689590713473206898847759084779052582026594546022463853940585885215951168491965708222649399180603818074200620463776135424884632162512403163793083921641631564740959529419359595852941166848940585952337613333022396096584117954892216031229237302943701877588456738335398602461675225081791820393153757504952636234951323237820036543581047826906120927972487366805292115792231423684261262330394324750785450942589751755390156647751460719351439969059949569615302809050721500330239005077889855323917509948255722081644689442127297605422579707142646660768825302832201908302295573257427896031830742328565032949",
            "65537",
        ) {
            out.push(Arc::new(RsaPublicKeyEntry {
                fingerprint: -5_595_554_452_916_591_101,
                key: test,
            }));
        }
        out
    })
}

/// Generates a permanent `auth_key` against a live Telegram `media_only` endpoint using
/// `p_q_inner_data_dc#a9f55f95` with negative `dc = -|dc_id|` per MTProto 2.0.
pub(crate) async fn generate_media_only_auth_key(
    addr: SocketAddr,
    proxy_url: Option<&str>,
    dc_id: i32,
    timeout: Option<Duration>,
) -> Result<Zeroizing<[u8; 256]>, ProtocolError> {
    let neg_dc = -dc_id.saturating_abs();
    let step_timeout = Some(capped(timeout, Duration::from_secs(10)));
    generate_auth_key_with_rsa_inner(
        make_server_addr(addr, proxy_url),
        builtin_telegram_rsa_keys(),
        Some(neg_dc),
        step_timeout,
    )
    .await
}

/// Executes MTProto 3-step DH key generation against a DC or CDN DC using explicit RSA public keys.
pub(crate) async fn generate_auth_key_with_rsa(
    addr: ServerAddr,
    keys: &[Arc<RsaPublicKeyEntry>],
    timeout: Option<Duration>,
) -> Result<Zeroizing<[u8; 256]>, ProtocolError> {
    generate_auth_key_with_rsa_inner(addr, keys, None, timeout).await
}

async fn dh_step_with_timeout<T, F>(timeout: Option<Duration>, fut: F) -> Result<T, ProtocolError>
where
    F: std::future::Future<Output = T>,
{
    with_timeout(timeout, fut).await.map_err(|dur| {
        ProtocolError::TransientDisconnect(format!(
            "DH auth key generation timed out after {dur:?}"
        ))
    })
}

struct DhStep1 {
    nonce: [u8; 16],
    server_nonce: [u8; 16],
    new_nonce: Zeroizing<[u8; 32]>,
    dh_ok: tl::types::ServerDhParamsOk,
}

async fn dh_step1_req_dh_params(
    sender: &mut Sender<transport::Full, mtp::Plain>,
    keys: &[Arc<RsaPublicKeyEntry>],
    pq_dc: Option<i32>,
    timeout: Option<Duration>,
) -> Result<DhStep1, ProtocolError> {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce)
        .map_err(|e| ProtocolError::ProtocolViolation(format!("RNG failed: {e}")))?;

    let tl::enums::ResPq::Pq(res_pq) =
        dh_step_with_timeout(timeout, sender.invoke(&tl::functions::ReqPqMulti { nonce }))
            .await?
            .map_err(ProtocolError::from_invocation_error)?;

    if res_pq.nonce != nonce {
        return Err(ProtocolError::ProtocolViolation(
            "CDN ResPq nonce mismatch".to_string(),
        ));
    }
    let pq_buf: [u8; 8] =
        res_pq.pq.as_slice().try_into().map_err(|_| {
            ProtocolError::ProtocolViolation("CDN ResPq invalid pq length".to_string())
        })?;
    let pq = u64::from_be_bytes(pq_buf);
    let (p, q) = factorize(pq);

    let matched = res_pq
        .server_public_key_fingerprints
        .iter()
        .find_map(|fp| keys.iter().find(|k| k.fingerprint == *fp))
        .ok_or_else(|| {
            ProtocolError::ProtocolViolation(format!(
                "CDN server RSA fingerprints {:?} do not match help.getCdnConfig",
                res_pq.server_public_key_fingerprints
            ))
        })?;

    let mut rand_step2 = Zeroizing::new([0u8; 32 + 224]);
    getrandom::fill(rand_step2.as_mut())
        .map_err(|e| ProtocolError::ProtocolViolation(format!("RNG failed: {e}")))?;
    let mut new_nonce = Zeroizing::new([0u8; 32]);
    new_nonce.copy_from_slice(&rand_step2[..32]);
    let mut rsa_rand = Zeroizing::new([0u8; 224]);
    rsa_rand.copy_from_slice(&rand_step2[32..]);

    let p_bytes = trim_leading_zeros(&p.to_be_bytes()).to_vec();
    let q_bytes = trim_leading_zeros(&q.to_be_bytes()).to_vec();
    let pq_inner = Zeroizing::new(match pq_dc {
        Some(dc) => tl::enums::PQInnerData::Dc(tl::types::PQInnerDataDc {
            pq: pq.to_be_bytes().to_vec(),
            p: p_bytes.clone(),
            q: q_bytes.clone(),
            nonce,
            server_nonce: res_pq.server_nonce,
            new_nonce: *new_nonce,
            dc,
        })
        .to_bytes(),
        None => tl::enums::PQInnerData::Data(tl::types::PQInnerData {
            pq: pq.to_be_bytes().to_vec(),
            p: p_bytes.clone(),
            q: q_bytes.clone(),
            nonce,
            server_nonce: res_pq.server_nonce,
            new_nonce: *new_nonce,
        })
        .to_bytes(),
    });

    let encrypted_data = rsa::encrypt_hashed(&pq_inner, &matched.key, &rsa_rand);
    let dh_params = dh_step_with_timeout(
        timeout,
        sender.invoke(&tl::functions::ReqDhParams {
            nonce,
            server_nonce: res_pq.server_nonce,
            p: p_bytes,
            q: q_bytes,
            public_key_fingerprint: matched.fingerprint,
            encrypted_data,
        }),
    )
    .await?
    .map_err(ProtocolError::from_invocation_error)?;

    let dh_ok = match dh_params {
        tl::enums::ServerDhParams::Ok(ok) => ok,
        tl::enums::ServerDhParams::Fail(_) => {
            return Err(ProtocolError::ProtocolViolation(
                "CDN ServerDhParamsFail".to_string(),
            ));
        }
    };
    if dh_ok.nonce != nonce || dh_ok.server_nonce != res_pq.server_nonce {
        return Err(ProtocolError::ProtocolViolation(
            "CDN ServerDhParams nonce mismatch".to_string(),
        ));
    }
    Ok(DhStep1 {
        nonce,
        server_nonce: res_pq.server_nonce,
        new_nonce,
        dh_ok,
    })
}

async fn dh_step2_decrypt_and_verify_inner(
    step1: &mut DhStep1,
    aes_key: &[u8; 32],
    aes_iv: &[u8; 32],
) -> Result<(BigUint, BigUint, BigUint), ProtocolError> {
    aes_ige_decrypt(&mut step1.dh_ok.encrypted_answer, aes_key, aes_iv)?;
    let plain_answer = &step1.dh_ok.encrypted_answer;
    if plain_answer.len() < 20 {
        return Err(ProtocolError::ProtocolViolation(
            "CDN ServerDhInnerData too short".to_string(),
        ));
    }

    let mut cursor = Cursor::from_slice(&plain_answer[20..]);
    let tl::enums::ServerDhInnerData::Data(inner) =
        tl::enums::ServerDhInnerData::deserialize(&mut cursor)
            .map_err(|e| ProtocolError::ProtocolViolation(format!("CDN DH inner decode: {e}")))?;

    let expected_hash: [u8; 20] = Sha1::digest(&plain_answer[20..20 + cursor.pos()]).into();
    if !constant_time_eq(&plain_answer[..20], &expected_hash) {
        return Err(ProtocolError::ProtocolViolation(
            "CDN DH answer SHA1 mismatch".to_string(),
        ));
    }
    if inner.nonce != step1.nonce || inner.server_nonce != step1.server_nonce {
        return Err(ProtocolError::ProtocolViolation(
            "CDN ServerDhInnerData nonce mismatch".to_string(),
        ));
    }

    let dh_prime = BigUint::from_bytes_be(&inner.dh_prime);
    let dh_prime_for_check = dh_prime.clone();
    let g_for_check = inner.g;
    let prime_ok = tokio::task::spawn_blocking(move || {
        check_dh_prime(&dh_prime_for_check, g_for_check).unwrap_or(false)
    })
    .await
    .map_err(|e| {
        ProtocolError::ProtocolViolation(format!("CDN DH prime safety task failed: {e}"))
    })?;
    if !prime_ok {
        return Err(ProtocolError::ProtocolViolation(
            "CDN DH prime failed safety check".to_string(),
        ));
    }

    let g = BigUint::from(inner.g as u32);
    let g_a = BigUint::from_bytes_be(&inner.g_a);
    let safety_low = BigUint::from(1u32) << (2048 - 64);
    let safety_high = &dh_prime - &safety_low;
    if g_a <= safety_low || g_a >= safety_high {
        return Err(ProtocolError::ProtocolViolation(
            "CDN g_a out of safe range".to_string(),
        ));
    }
    Ok((dh_prime, g, g_a))
}

async fn generate_auth_key_with_rsa_inner(
    addr: ServerAddr,
    keys: &[Arc<RsaPublicKeyEntry>],
    pq_dc: Option<i32>,
    timeout: Option<Duration>,
) -> Result<Zeroizing<[u8; 256]>, ProtocolError> {
    let mut sender = dh_step_with_timeout(
        timeout,
        Sender::connect(transport::Full::new(), mtp::Plain::new(), addr),
    )
    .await?
    .map_err(|e| ProtocolError::TransientDisconnect(format!("CDN TCP connect failed: {e}")))?;

    let mut step1 = dh_step1_req_dh_params(&mut sender, keys, pq_dc, timeout).await?;
    let (raw_key, raw_iv) =
        grammers_crypto::generate_key_data_from_nonce(&step1.server_nonce, &step1.new_nonce);
    let aes_key = Zeroizing::new(raw_key);
    let aes_iv = Zeroizing::new(raw_iv);

    let (dh_prime, g, g_a) =
        dh_step2_decrypt_and_verify_inner(&mut step1, &aes_key, &aes_iv).await?;

    let mut rand_step3 = Zeroizing::new([0u8; 256 + 16]);
    getrandom::fill(rand_step3.as_mut())
        .map_err(|e| ProtocolError::ProtocolViolation(format!("RNG failed: {e}")))?;
    let b_bytes = Zeroizing::new({
        let mut arr = [0u8; 256];
        arr.copy_from_slice(&rand_step3[..256]);
        arr
    });
    let (g_b, gab) = tokio::task::spawn_blocking(move || {
        let safety_low = BigUint::from(1u32) << (2048 - 64);
        let safety_high = &dh_prime - &safety_low;
        let b = BigUint::from_bytes_be(b_bytes.as_slice());
        let g_b = g.modpow(&b, &dh_prime);
        if g_b <= safety_low || g_b >= safety_high {
            return Err(ProtocolError::ProtocolViolation(
                "CDN g_b out of safe range".to_string(),
            ));
        }
        let gab = g_a.modpow(&b, &dh_prime);
        Ok((g_b, gab))
    })
    .await
    .map_err(|e| ProtocolError::ProtocolViolation(format!("CDN DH modpow task panicked: {e}")))??;

    let client_inner = tl::enums::ClientDhInnerData::Data(tl::types::ClientDhInnerData {
        nonce: step1.nonce,
        server_nonce: step1.server_nonce,
        retry_id: 0,
        g_b: g_b.to_bytes_be(),
    })
    .to_bytes();
    let client_sha: [u8; 20] = Sha1::digest(&client_inner).into();
    let mut client_buf = Vec::with_capacity(20 + client_inner.len() + 16);
    client_buf.extend_from_slice(&client_sha);
    client_buf.extend_from_slice(&client_inner);
    let pad_len = (16 - (client_buf.len() % 16)) % 16;
    client_buf.extend_from_slice(&rand_step3[256..256 + pad_len]);
    aes_ige_encrypt(&mut client_buf, &aes_key, &aes_iv)?;

    let answer = dh_step_with_timeout(
        timeout,
        sender.invoke(&tl::functions::SetClientDhParams {
            nonce: step1.nonce,
            server_nonce: step1.server_nonce,
            encrypted_data: client_buf,
        }),
    )
    .await?
    .map_err(ProtocolError::from_invocation_error)?;

    let mut key_bytes = Zeroizing::new([0u8; 256]);
    let gab_bytes = Zeroizing::new(gab.to_bytes_be());
    if gab_bytes.len() > 256 {
        return Err(ProtocolError::ProtocolViolation(
            "CDN DH key exceeds 256 bytes".to_string(),
        ));
    }
    key_bytes[256 - gab_bytes.len()..].copy_from_slice(&gab_bytes);
    let auth_key = AuthKey::from_bytes(*key_bytes);

    match answer {
        tl::enums::SetClientDhParamsAnswer::DhGenOk(ok) => {
            if ok.nonce != step1.nonce || ok.server_nonce != step1.server_nonce {
                return Err(ProtocolError::ProtocolViolation(
                    "CDN DhGenOk nonce mismatch".to_string(),
                ));
            }
            let expected = auth_key.calc_new_nonce_hash(&step1.new_nonce, 1);
            if !constant_time_eq(&ok.new_nonce_hash1, &expected) {
                return Err(ProtocolError::ProtocolViolation(
                    "CDN DhGenOk new_nonce_hash1 mismatch".to_string(),
                ));
            }
            Ok(key_bytes)
        }
        _ => Err(ProtocolError::ProtocolViolation(
            "CDN DH key exchange rejected".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::Mutex;

    use super::*;

    #[tokio::test]
    async fn generate_auth_key_with_rsa_aborts_promptly_on_tarpit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind tarpit");
        let addr = listener.local_addr().expect("tarpit addr");
        let held = Arc::new(Mutex::new(Vec::new()));
        let held_clone = Arc::clone(&held);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                held_clone.lock().await.push(stream);
            }
        });

        let started = std::time::Instant::now();
        let err = generate_auth_key_with_rsa(
            make_server_addr(addr, None),
            &[],
            Some(Duration::from_millis(150)),
        )
        .await
        .expect_err("DH tarpit must time out");
        let elapsed = started.elapsed();

        assert!(
            matches!(err, ProtocolError::TransientDisconnect(ref msg) if msg.contains("timed out")),
            "unexpected error: {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "DH tarpit took {elapsed:?}, expected <= 2s"
        );
        task.abort();
    }
}
