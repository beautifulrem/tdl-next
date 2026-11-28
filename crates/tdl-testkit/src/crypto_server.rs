use std::io::{Read, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use crc32fast::Hasher;
use flate2::read::GzDecoder;
use grammers_crypto::AuthKey;
use grammers_tl_types::{self as tl, Cursor, Deserializable, Identifiable, Serializable};
use num_bigint::{BigInt, BigUint, Sign};
use sha1::{Digest as _, Sha1};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use tdl_protocol::compute_rsa_fingerprint;

/// MTProto 2.0 `gzip_packed#3072cfa1`.
const GZIP_PACKED_CONSTRUCTOR_ID: u32 = 0x3072_cfa1;
/// MTProto 2.0 `msg_container#73f1f8dc`.
const MSG_CONTAINER_CONSTRUCTOR_ID: u32 = 0x73f1_f8dc;
/// MTProto 2.0 `rpc_result#f35c6d01`.
const RPC_RESULT_CONSTRUCTOR_ID: u32 = 0xf35c_6d01;
/// Maximum allowed `Full` MTProto TCP frame length (32 MiB) to prevent unbounded allocation.
const MAX_FRAME_LEN: i32 = 32 * 1024 * 1024;
/// Maximum messages allowed inside a single `msg_container`.
const MAX_CONTAINER_MSGS: i32 = 4096;
/// Maximum recursion depth for unpacking nested `msg_container` / `gzip_packed` wrappers.
const MAX_UNPACK_DEPTH: usize = 16;

/// Deterministic 2048-bit test-only RSA keypair for `MockCdnDc`.
#[derive(Debug, Clone)]
pub struct TestRsaKeypair {
    pub n: BigUint,
    pub e: BigUint,
    pub d: BigUint,
    pub fingerprint: i64,
    pub pkcs1_pem: String,
}

impl TestRsaKeypair {
    /// Generates a deterministic 2048-bit RSA keypair from two fixed 1024-bit test primes.
    ///
    /// Strictly for offline `tdl-testkit` mock CDN DH testing (never used for production secrets).
    pub fn deterministic_test_keypair() -> Self {
        // Two 1024-bit verified primes (2^1023 + 0x483, 3*2^1022 + 0x40d)
        let p_hex = concat!(
            "8000000000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000483"
        );
        let q_hex = concat!(
            "c000000000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "000000000000000000000000000000000000000000000000000000000000040d"
        );
        Self::from_prime_hex(p_hex, q_hex)
    }

    /// Generates a distinct deterministic 2048-bit RSA keypair for primary/media DC pre-auth testing.
    pub fn deterministic_dc_test_keypair() -> Self {
        // Two 1024-bit verified primes (2^1023 + 0x1275, 3*2^1022 + 0x2089)
        let p_hex = concat!(
            "8000000000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000001275"
        );
        let q_hex = concat!(
            "c000000000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000002089"
        );
        Self::from_prime_hex(p_hex, q_hex)
    }

    fn from_prime_hex(p_hex: &str, q_hex: &str) -> Self {
        let p = BigUint::parse_bytes(p_hex.as_bytes(), 16).expect("valid hex prime p");
        let q = BigUint::parse_bytes(q_hex.as_bytes(), 16).expect("valid hex prime q");
        let n = &p * &q;
        let e = BigUint::from(65537u32);
        let phi = (&p - 1u32) * (&q - 1u32);
        let d = modinv(&e, &phi).expect("e invertible mod phi");

        let n_be = n.to_bytes_be();
        let e_be = e.to_bytes_be();
        let fingerprint = compute_rsa_fingerprint(&n_be, &e_be);
        let pkcs1_pem = encode_pkcs1_pem(&n_be, &e_be);

        Self {
            n,
            e,
            d,
            fingerprint,
            pkcs1_pem,
        }
    }

    /// Decrypts a 256-byte MTProto `rsa_pad` ciphertext produced by `grammers_crypto::rsa::encrypt_hashed`.
    pub fn decrypt_rsa_pad(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        if ciphertext.len() != 256 {
            return Err(format!(
                "expected 256-byte RSA block, got {}",
                ciphertext.len()
            ));
        }
        let c = BigUint::from_bytes_be(ciphertext);
        let m = c.modpow(&self.d, &self.n);
        let mut block = [0u8; 256];
        let m_bytes = m.to_bytes_be();
        if m_bytes.len() > 256 {
            return Err("RSA decrypted block > 256 bytes".to_string());
        }
        block[256 - m_bytes.len()..].copy_from_slice(&m_bytes);

        let temp_key_xor = &block[0..32];
        let mut aes_encrypted = block[32..256].to_vec();
        let aes_hash: [u8; 32] = Sha256::digest(&aes_encrypted).into();
        let mut temp_key = [0u8; 32];
        for i in 0..32 {
            temp_key[i] = temp_key_xor[i] ^ aes_hash[i];
        }

        grammers_crypto::aes::ige_decrypt(&mut aes_encrypted, &temp_key, &[0u8; 32]);
        let data_pad_reversed = &aes_encrypted[0..192];
        let got_hash = &aes_encrypted[192..224];
        let data_with_padding: Vec<u8> = data_pad_reversed.iter().copied().rev().collect();

        let mut hasher = Sha256::new();
        hasher.update(temp_key);
        hasher.update(&data_with_padding);
        let expected_hash: [u8; 32] = hasher.finalize().into();
        if got_hash != expected_hash {
            return Err("RSA pad SHA-256 verification failed".to_string());
        }
        Ok(data_with_padding)
    }
}

fn modinv(a: &BigUint, m: &BigUint) -> Option<BigUint> {
    let a = BigInt::from_biguint(Sign::Plus, a.clone());
    let m_int = BigInt::from_biguint(Sign::Plus, m.clone());
    let mut t = BigInt::from(0);
    let mut newt = BigInt::from(1);
    let mut r = m_int.clone();
    let mut newr = a;

    while newr != BigInt::from(0) {
        let q = &r / &newr;
        let next_t = &t - &q * &newt;
        t = newt;
        newt = next_t;
        let next_r = &r - &q * &newr;
        r = newr;
        newr = next_r;
    }
    if r > BigInt::from(1) {
        return None;
    }
    if t < BigInt::from(0) {
        t += &m_int;
    }
    t.to_biguint()
}

fn encode_pkcs1_pem(n_be: &[u8], e_be: &[u8]) -> String {
    let n_int = der_integer(n_be);
    let e_int = der_integer(e_be);
    let mut seq_body = Vec::with_capacity(n_int.len() + e_int.len());
    seq_body.extend_from_slice(&n_int);
    seq_body.extend_from_slice(&e_int);
    let der = der_tlv(0x30, &seq_body);
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let mut pem = String::from("-----BEGIN RSA PUBLIC KEY-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        pem.push('\n');
    }
    pem.push_str("-----END RSA PUBLIC KEY-----\n");
    pem
}

fn der_integer(be: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(be.len() + 1);
    if be.first().is_none_or(|&b| b & 0x80 != 0) {
        body.push(0);
    }
    body.extend_from_slice(be);
    der_tlv(0x02, &body)
}

fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 6);
    out.push(tag);
    if body.len() < 128 {
        out.push(body.len() as u8);
    } else {
        let len_bytes = body.len().to_be_bytes();
        let trimmed = &len_bytes[len_bytes.iter().position(|&b| b != 0).unwrap_or(0)..];
        out.push(0x80 | (trimmed.len() as u8));
        out.extend_from_slice(trimmed);
    }
    out.extend_from_slice(body);
    out
}

/// Decrypted MTProto 2.0 client message.
#[derive(Debug, Clone)]
pub struct ClientMessage {
    pub salt: i64,
    pub session_id: i64,
    pub msg_id: i64,
    pub seq_no: i32,
    pub body: Vec<u8>,
}

/// Server-side `Full` MTProto transport framing state.
#[derive(Debug, Default)]
pub struct FullServerTransport {
    recv_seq: i32,
    send_seq: i32,
}

impl FullServerTransport {
    /// Reads and validates one `Full` MTProto TCP frame.
    pub async fn read_frame<R: AsyncReadExt + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<Option<Vec<u8>>, String> {
        let mut len_buf = [0u8; 4];
        match reader.read_exact(&mut len_buf).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(format!("read len failed: {e}")),
        }
        let len = i32::from_le_bytes(len_buf);
        if !(12..=MAX_FRAME_LEN).contains(&len) {
            return Err(format!("invalid Full frame len {len}"));
        }
        let len_usize = len as usize;
        let mut rest = vec![0u8; len_usize - 4];
        reader
            .read_exact(&mut rest)
            .await
            .map_err(|e| format!("read frame body failed: {e}"))?;

        let seq = i32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]);
        if seq != self.recv_seq {
            return Err(format!(
                "Full seq mismatch: expected {}, got {seq}",
                self.recv_seq
            ));
        }
        self.recv_seq += 1;

        let crc_offset = rest.len() - 4;
        let got_crc = u32::from_le_bytes([
            rest[crc_offset],
            rest[crc_offset + 1],
            rest[crc_offset + 2],
            rest[crc_offset + 3],
        ]);
        let mut hasher = Hasher::new();
        hasher.update(&len_buf);
        hasher.update(&rest[..crc_offset]);
        let expected_crc = hasher.finalize();
        if got_crc != expected_crc {
            return Err("Full frame CRC mismatch".to_string());
        }

        Ok(Some(rest[4..crc_offset].to_vec()))
    }

    /// Writes one `Full` MTProto TCP frame.
    pub async fn write_frame<W: AsyncWriteExt + Unpin>(
        &mut self,
        writer: &mut W,
        payload: &[u8],
    ) -> Result<(), String> {
        let total_len = (payload.len() + 12) as i32;
        let mut frame = Vec::with_capacity(total_len as usize);
        frame.extend_from_slice(&total_len.to_le_bytes());
        frame.extend_from_slice(&self.send_seq.to_le_bytes());
        frame.extend_from_slice(payload);
        let mut hasher = Hasher::new();
        hasher.update(&frame);
        let crc = hasher.finalize();
        frame.extend_from_slice(&crc.to_le_bytes());
        self.send_seq += 1;
        writer
            .write_all(&frame)
            .await
            .map_err(|e| format!("write frame failed: {e}"))?;
        writer
            .flush()
            .await
            .map_err(|e| format!("flush frame failed: {e}"))
    }
}

/// Computes MTProto 2.0 `(aes_key, aes_iv)` for `x = 0` (client->server) or `x = 8` (server->client).
fn calc_key(auth_key: &AuthKey, msg_key: &[u8; 16], x: usize) -> ([u8; 32], [u8; 32]) {
    let raw = auth_key.to_bytes();
    let mut sha256_a_in = Vec::with_capacity(52);
    sha256_a_in.extend_from_slice(msg_key);
    sha256_a_in.extend_from_slice(&raw[x..x + 36]);
    let sha256_a: [u8; 32] = Sha256::digest(&sha256_a_in).into();

    let mut sha256_b_in = Vec::with_capacity(52);
    sha256_b_in.extend_from_slice(&raw[40 + x..40 + x + 36]);
    sha256_b_in.extend_from_slice(msg_key);
    let sha256_b: [u8; 32] = Sha256::digest(&sha256_b_in).into();

    let mut aes_key = [0u8; 32];
    aes_key[0..8].copy_from_slice(&sha256_a[0..8]);
    aes_key[8..24].copy_from_slice(&sha256_b[8..24]);
    aes_key[24..32].copy_from_slice(&sha256_a[24..32]);

    let mut aes_iv = [0u8; 32];
    aes_iv[0..8].copy_from_slice(&sha256_b[0..8]);
    aes_iv[8..24].copy_from_slice(&sha256_a[8..24]);
    aes_iv[24..32].copy_from_slice(&sha256_b[24..32]);

    (aes_key, aes_iv)
}

/// Symmetric server-side decryption (`x = 0`) of a client MTProto 2.0 encrypted packet,
/// unpacking `msg_container` and `gzip_packed` payloads recursively.
pub fn server_decrypt_v2(packet: &[u8], auth_key: &AuthKey) -> Result<Vec<ClientMessage>, String> {
    if packet.len() < 24 + 32 || !(packet.len() - 24).is_multiple_of(16) {
        return Err("invalid encrypted packet length".to_string());
    }
    let key_id = &packet[0..8];
    if key_id != auth_key.key_id() {
        return Err("auth_key_id mismatch".to_string());
    }
    let mut msg_key = [0u8; 16];
    msg_key.copy_from_slice(&packet[8..24]);

    let (aes_key, aes_iv) = calc_key(auth_key, &msg_key, 0);
    let mut buf = packet[24..].to_vec();
    grammers_crypto::aes::ige_decrypt(&mut buf, &aes_key, &aes_iv);

    let raw = auth_key.to_bytes();
    let mut hasher = Sha256::new();
    hasher.update(&raw[88..88 + 32]);
    hasher.update(&buf);
    let expected: [u8; 32] = hasher.finalize().into();
    if msg_key != expected[8..24] {
        return Err("client msg_key mismatch".to_string());
    }

    if buf.len() < 32 {
        return Err("decrypted buffer too small".to_string());
    }
    let salt = i64::from_le_bytes(buf[0..8].try_into().map_err(|_| "salt")?);
    let session_id = i64::from_le_bytes(buf[8..16].try_into().map_err(|_| "session_id")?);
    let msg_id = i64::from_le_bytes(buf[16..24].try_into().map_err(|_| "msg_id")?);
    let seq_no = i32::from_le_bytes(buf[24..28].try_into().map_err(|_| "seq_no")?);
    let len_i32 = i32::from_le_bytes(buf[28..32].try_into().map_err(|_| "len")?);
    if len_i32 < 0 {
        return Err(format!("negative message length {len_i32}"));
    }
    let len = len_i32 as usize;
    if len > buf.len() - 32 {
        return Err("message length exceeds decrypted buffer".to_string());
    }

    let body = buf[32..32 + len].to_vec();
    unpack_client_messages(salt, session_id, msg_id, seq_no, body, 0)
}

fn unpack_client_messages(
    salt: i64,
    session_id: i64,
    msg_id: i64,
    seq_no: i32,
    body: Vec<u8>,
    depth: usize,
) -> Result<Vec<ClientMessage>, String> {
    if depth >= MAX_UNPACK_DEPTH {
        return Err("max message unpack depth exceeded".to_string());
    }
    if body.len() < 4 {
        return Err("empty message body".to_string());
    }
    let cid = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
    match cid {
        GZIP_PACKED_CONSTRUCTOR_ID => {
            let mut cur = Cursor::from_slice(&body[4..]);
            let packed = Vec::<u8>::deserialize(&mut cur).map_err(|e| e.to_string())?;
            let dec = GzDecoder::new(packed.as_slice());
            let max_unpacked = MAX_FRAME_LEN as usize;
            let mut unpacked = Vec::new();
            dec.take((max_unpacked + 1) as u64)
                .read_to_end(&mut unpacked)
                .map_err(|e| e.to_string())?;
            if unpacked.len() > max_unpacked {
                return Err("gzip_packed payload exceeds maximum size".to_string());
            }
            unpack_client_messages(salt, session_id, msg_id, seq_no, unpacked, depth + 1)
        }
        MSG_CONTAINER_CONSTRUCTOR_ID => {
            let payload = &body[4..];
            let mut cur = Cursor::from_slice(payload);
            let count_i32 = i32::deserialize(&mut cur).map_err(|e| e.to_string())?;
            if !(0..=MAX_CONTAINER_MSGS).contains(&count_i32) {
                return Err(format!("invalid msg_container count {count_i32}"));
            }
            let count = count_i32 as usize;
            let mut out = Vec::with_capacity(count.min(64));
            for _ in 0..count {
                let inner_msg_id = i64::deserialize(&mut cur).map_err(|e| e.to_string())?;
                let inner_seq_no = i32::deserialize(&mut cur).map_err(|e| e.to_string())?;
                let inner_len_i32 = i32::deserialize(&mut cur).map_err(|e| e.to_string())?;
                if inner_len_i32 < 0 {
                    return Err(format!(
                        "negative msg_container inner length {inner_len_i32}"
                    ));
                }
                let inner_len = inner_len_i32 as usize;
                let remaining = payload.len().saturating_sub(cur.pos());
                if inner_len > remaining {
                    return Err(format!(
                        "msg_container inner length {inner_len} exceeds remaining {remaining} bytes"
                    ));
                }
                let mut inner_body = vec![0u8; inner_len];
                cur.read_exact(&mut inner_body).map_err(|e| e.to_string())?;
                out.extend(unpack_client_messages(
                    salt,
                    session_id,
                    inner_msg_id,
                    inner_seq_no,
                    inner_body,
                    depth + 1,
                )?);
            }
            Ok(out)
        }
        _ => Ok(vec![ClientMessage {
            salt,
            session_id,
            msg_id,
            seq_no,
            body,
        }]),
    }
}

/// Symmetric server-side encryption (`x = 8`) of a server->client MTProto 2.0 packet.
pub fn server_encrypt_v2(
    auth_key: &AuthKey,
    salt: i64,
    session_id: i64,
    server_msg_id: i64,
    seq_no: i32,
    body: &[u8],
) -> Vec<u8> {
    let mut plaintext = Vec::with_capacity(32 + body.len() + 32);
    plaintext.extend_from_slice(&salt.to_le_bytes());
    plaintext.extend_from_slice(&session_id.to_le_bytes());
    plaintext.extend_from_slice(&server_msg_id.to_le_bytes());
    plaintext.extend_from_slice(&seq_no.to_le_bytes());
    plaintext.extend_from_slice(&(body.len() as i32).to_le_bytes());
    plaintext.extend_from_slice(body);

    let (pad_bytes, pad_len) = grammers_crypto::get_padding_data_v2(plaintext.len());
    plaintext.extend_from_slice(&pad_bytes[..pad_len]);

    let raw = auth_key.to_bytes();
    let mut hasher = Sha256::new();
    hasher.update(&raw[88 + 8..88 + 8 + 32]);
    hasher.update(&plaintext);
    let msg_key_large: [u8; 32] = hasher.finalize().into();
    let mut msg_key = [0u8; 16];
    msg_key.copy_from_slice(&msg_key_large[8..24]);

    let (aes_key, aes_iv) = calc_key(auth_key, &msg_key, 8);
    grammers_crypto::aes::ige_encrypt(&mut plaintext, &aes_key, &aes_iv);

    let mut out = Vec::with_capacity(24 + plaintext.len());
    out.extend_from_slice(&auth_key.key_id());
    out.extend_from_slice(&msg_key);
    out.extend_from_slice(&plaintext);
    out
}

/// Wraps a TL-serialized response body in `rpc_result#f35c6d01`.
pub fn encode_rpc_result(req_msg_id: i64, result_bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + result_bytes.len());
    out.extend_from_slice(&RPC_RESULT_CONSTRUCTOR_ID.to_le_bytes());
    out.extend_from_slice(&req_msg_id.to_le_bytes());
    out.extend_from_slice(result_bytes);
    out
}

/// Wraps an RPC error inside `rpc_result#f35c6d01`.
pub fn encode_rpc_error(req_msg_id: i64, error_code: i32, error_message: &str) -> Vec<u8> {
    let err = tl::enums::RpcError::Error(tl::types::RpcError {
        error_code,
        error_message: error_message.to_string(),
    })
    .to_bytes();
    encode_rpc_result(req_msg_id, &err)
}

/// Wraps a gzipped response body inside `gzip_packed#3072cfa1`.
pub fn gzip_pack(raw: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let _ = encoder.write_all(raw);
    let compressed = encoder.finish().unwrap_or_default();
    let mut out = Vec::with_capacity(8 + compressed.len());
    out.extend_from_slice(&GZIP_PACKED_CONSTRUCTOR_ID.to_le_bytes());
    compressed.serialize(&mut |b| out.extend_from_slice(b));
    out
}

/// Unpacks an unencrypted MTProto plain packet: `[auth_key_id=0 (8B), msg_id (8B), len (4B), body]`.
pub fn decode_plain_packet(packet: &[u8]) -> Result<(i64, Vec<u8>), String> {
    if packet.len() < 20 {
        return Err("plain packet too short".to_string());
    }
    let key_id = i64::from_le_bytes(packet[0..8].try_into().map_err(|_| "key_id")?);
    if key_id != 0 {
        return Err("expected auth_key_id == 0 for plain packet".to_string());
    }
    let msg_id = i64::from_le_bytes(packet[8..16].try_into().map_err(|_| "msg_id")?);
    let len_i32 = i32::from_le_bytes(packet[16..20].try_into().map_err(|_| "len")?);
    if len_i32 < 0 {
        return Err(format!("negative plain packet length {len_i32}"));
    }
    let len = len_i32 as usize;
    if len > packet.len() - 20 {
        return Err("plain packet length out of bounds".to_string());
    }
    Ok((msg_id, packet[20..20 + len].to_vec()))
}

/// Encodes an unencrypted MTProto plain response packet (`auth_key_id=0`).
pub fn encode_plain_packet(server_msg_id: i64, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(20 + body.len());
    out.extend_from_slice(&0i64.to_le_bytes());
    out.extend_from_slice(&server_msg_id.to_le_bytes());
    out.extend_from_slice(&(body.len() as i32).to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// Generates a server message ID (guaranteed odd, `msg_id % 4 == 1`).
pub fn next_server_msg_id(last: &mut i64) -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut id = ((secs << 32) | 1) as i64;
    if id <= *last {
        id = *last + 4;
    }
    *last = id;
    id
}

/// Standard 2048-bit Telegram DH prime used in MTProto auth key exchange.
pub const TEST_DH_PRIME: [u8; 256] = [
    0xC7, 0x1C, 0xAE, 0xB9, 0xC6, 0xB1, 0xC9, 0x04, 0x8E, 0x6C, 0x52, 0x2F, 0x70, 0xF1, 0x3F, 0x73,
    0x98, 0x0D, 0x40, 0x23, 0x8E, 0x3E, 0x21, 0xC1, 0x49, 0x34, 0xD0, 0x37, 0x56, 0x3D, 0x93, 0x0F,
    0x48, 0x19, 0x8A, 0x0A, 0xA7, 0xC1, 0x40, 0x58, 0x22, 0x94, 0x93, 0xD2, 0x25, 0x30, 0xF4, 0xDB,
    0xFA, 0x33, 0x6F, 0x6E, 0x0A, 0xC9, 0x25, 0x13, 0x95, 0x43, 0xAE, 0xD4, 0x4C, 0xCE, 0x7C, 0x37,
    0x20, 0xFD, 0x51, 0xF6, 0x94, 0x58, 0x70, 0x5A, 0xC6, 0x8C, 0xD4, 0xFE, 0x6B, 0x6B, 0x13, 0xAB,
    0xDC, 0x97, 0x46, 0x51, 0x29, 0x69, 0x32, 0x84, 0x54, 0xF1, 0x8F, 0xAF, 0x8C, 0x59, 0x5F, 0x64,
    0x24, 0x77, 0xFE, 0x96, 0xBB, 0x2A, 0x94, 0x1D, 0x5B, 0xCD, 0x1D, 0x4A, 0xC8, 0xCC, 0x49, 0x88,
    0x07, 0x08, 0xFA, 0x9B, 0x37, 0x8E, 0x3C, 0x4F, 0x3A, 0x90, 0x60, 0xBE, 0xE6, 0x7C, 0xF9, 0xA4,
    0xA4, 0xA6, 0x95, 0x81, 0x10, 0x51, 0x90, 0x7E, 0x16, 0x27, 0x53, 0xB5, 0x6B, 0x0F, 0x6B, 0x41,
    0x0D, 0xBA, 0x74, 0xD8, 0xA8, 0x4B, 0x2A, 0x14, 0xB3, 0x14, 0x4E, 0x0E, 0xF1, 0x28, 0x47, 0x54,
    0xFD, 0x17, 0xED, 0x95, 0x0D, 0x59, 0x65, 0xB4, 0xB9, 0xDD, 0x46, 0x58, 0x2D, 0xB1, 0x17, 0x8D,
    0x16, 0x9C, 0x6B, 0xC4, 0x65, 0xB0, 0xD6, 0xFF, 0x9C, 0xA3, 0x92, 0x8F, 0xEF, 0x5B, 0x9A, 0xE4,
    0xE4, 0x18, 0xFC, 0x15, 0xE8, 0x3E, 0xBE, 0xA0, 0xF8, 0x7F, 0xA9, 0xFF, 0x5E, 0xED, 0x70, 0x05,
    0x0D, 0xED, 0x28, 0x49, 0xF4, 0x7B, 0xF9, 0x59, 0xD9, 0x56, 0x85, 0x0C, 0xE9, 0x29, 0x85, 0x1F,
    0x0D, 0x81, 0x15, 0xF6, 0x35, 0xB1, 0x05, 0xEE, 0x2E, 0x4E, 0x15, 0xD0, 0x4B, 0x24, 0x54, 0xBF,
    0x6F, 0x4F, 0xAD, 0xF0, 0x34, 0xB1, 0x04, 0x03, 0x11, 0x9C, 0xD8, 0xE3, 0xB9, 0x2F, 0xCC, 0x5B,
];

/// Stateful server-side handler for 3-step MTProto DH auth key generation (used by `MockCdnDc`).
#[derive(Debug, Default)]
pub struct PlainDhState {
    pub nonce: [u8; 16],
    pub server_nonce: [u8; 16],
    pub new_nonce: [u8; 32],
    pub a_secret: Option<BigUint>,
}

impl PlainDhState {
    pub fn handle_plain_rpc(
        &mut self,
        body: &[u8],
        rsa_key: &TestRsaKeypair,
    ) -> Result<(Vec<u8>, Option<AuthKey>), String> {
        let mut cur = Cursor::from_slice(body);
        let cid = u32::deserialize(&mut cur).map_err(|e| e.to_string())?;
        match cid {
            tl::functions::ReqPqMulti::CONSTRUCTOR_ID => {
                let req =
                    tl::functions::ReqPqMulti::deserialize(&mut cur).map_err(|e| e.to_string())?;
                self.nonce = req.nonce;
                getrandom::fill(&mut self.server_nonce).map_err(|e| e.to_string())?;
                // pq = 17 * 19 = 323 (fast factorization for tests)
                let pq: u64 = 17 * 19;
                let resp = tl::enums::ResPq::Pq(tl::types::ResPq {
                    nonce: self.nonce,
                    server_nonce: self.server_nonce,
                    pq: pq.to_be_bytes().to_vec(),
                    server_public_key_fingerprints: vec![rsa_key.fingerprint],
                })
                .to_bytes();
                Ok((resp, None))
            }
            tl::functions::ReqDhParams::CONSTRUCTOR_ID => {
                let req =
                    tl::functions::ReqDhParams::deserialize(&mut cur).map_err(|e| e.to_string())?;
                if req.public_key_fingerprint != rsa_key.fingerprint {
                    return Err("unknown RSA fingerprint".to_string());
                }
                let inner_padded = rsa_key.decrypt_rsa_pad(&req.encrypted_data)?;
                let mut inner_cur = Cursor::from_slice(&inner_padded);
                let inner = tl::enums::PQInnerData::deserialize(&mut inner_cur)
                    .map_err(|e| format!("PQInnerData deserialize: {e}"))?;
                if inner.nonce() != self.nonce || inner.server_nonce() != self.server_nonce {
                    return Err("PQInnerData nonce mismatch".to_string());
                }
                self.new_nonce = inner.new_nonce();

                let mut rand_a = [0u8; 256];
                getrandom::fill(&mut rand_a).map_err(|e| e.to_string())?;
                let a = BigUint::from_bytes_be(&rand_a);
                let dh_prime = BigUint::from_bytes_be(&TEST_DH_PRIME);
                let g = BigUint::from(3u32);
                let g_a = g.modpow(&a, &dh_prime);
                self.a_secret = Some(a);

                let server_time = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i32;
                let inner_dh = tl::enums::ServerDhInnerData::Data(tl::types::ServerDhInnerData {
                    nonce: self.nonce,
                    server_nonce: self.server_nonce,
                    g: 3,
                    dh_prime: TEST_DH_PRIME.to_vec(),
                    g_a: g_a.to_bytes_be(),
                    server_time,
                })
                .to_bytes();

                let sha: [u8; 20] = Sha1::digest(&inner_dh).into();
                let mut plain = Vec::with_capacity(20 + inner_dh.len() + 16);
                plain.extend_from_slice(&sha);
                plain.extend_from_slice(&inner_dh);
                let pad_len = (16 - (plain.len() % 16)) % 16;
                plain.resize(plain.len() + pad_len, 0x55);

                let (key, iv) = grammers_crypto::generate_key_data_from_nonce(
                    &self.server_nonce,
                    &self.new_nonce,
                );
                grammers_crypto::aes::ige_encrypt(&mut plain, &key, &iv);

                let resp = tl::enums::ServerDhParams::Ok(tl::types::ServerDhParamsOk {
                    nonce: self.nonce,
                    server_nonce: self.server_nonce,
                    encrypted_answer: plain,
                })
                .to_bytes();
                Ok((resp, None))
            }
            tl::functions::SetClientDhParams::CONSTRUCTOR_ID => {
                let req = tl::functions::SetClientDhParams::deserialize(&mut cur)
                    .map_err(|e| e.to_string())?;
                if req.encrypted_data.is_empty() || !req.encrypted_data.len().is_multiple_of(16) {
                    return Err(format!(
                        "invalid SetClientDhParams encrypted_data length {}",
                        req.encrypted_data.len()
                    ));
                }
                let (key, iv) = grammers_crypto::generate_key_data_from_nonce(
                    &self.server_nonce,
                    &self.new_nonce,
                );
                let mut dec = req.encrypted_data;
                grammers_crypto::aes::ige_decrypt(&mut dec, &key, &iv);
                if dec.len() < 20 {
                    return Err("ClientDhInnerData too short".to_string());
                }
                let mut c_cur = Cursor::from_slice(&dec[20..]);
                let tl::enums::ClientDhInnerData::Data(c_inner) =
                    tl::enums::ClientDhInnerData::deserialize(&mut c_cur)
                        .map_err(|e| e.to_string())?;

                let a = self
                    .a_secret
                    .take()
                    .ok_or_else(|| "missing DH secret a".to_string())?;
                let dh_prime = BigUint::from_bytes_be(&TEST_DH_PRIME);
                let g_b = BigUint::from_bytes_be(&c_inner.g_b);
                let gab = g_b.modpow(&a, &dh_prime);
                let gab_bytes = gab.to_bytes_be();
                let mut auth_bytes = [0u8; 256];
                auth_bytes[256 - gab_bytes.len()..].copy_from_slice(&gab_bytes);
                let auth_key = AuthKey::from_bytes(auth_bytes);
                let new_nonce_hash1 = auth_key.calc_new_nonce_hash(&self.new_nonce, 1);

                let resp = tl::enums::SetClientDhParamsAnswer::DhGenOk(tl::types::DhGenOk {
                    nonce: self.nonce,
                    server_nonce: self.server_nonce,
                    new_nonce_hash1,
                })
                .to_bytes();
                Ok((resp, Some(auth_key)))
            }
            other => Err(format!("unexpected plain constructor 0x{other:08x}")),
        }
    }
}
