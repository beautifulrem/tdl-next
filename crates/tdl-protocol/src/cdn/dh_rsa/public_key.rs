use crate::error::ProtocolError;
use base64::Engine as _;
use grammers_crypto::rsa;
use grammers_tl_types::Serializable;
use num_bigint::BigUint;
use sha1::{Digest as _, Sha1};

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
        if !(2040..=2048).contains(&n_big.bits())
            || e_big < BigUint::from(3u32)
            || !e_big.bit(0)
            || e_big >= n_big
        {
            return Err(ProtocolError::ProtocolViolation(
                "RSA public key modulus or exponent out of bounds".to_string(),
            ));
        }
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

pub(super) fn trim_leading_zeros(bytes: &[u8]) -> &[u8] {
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rsa_from_pem_rejects_small_modulus() {
        // Minimal PKCS#1 RSAPublicKey DER with n = 0x010001 (17-bit) and e = 65537.
        let der = [
            0x30, 0x0a, 0x02, 0x03, 0x01, 0x00, 0x01, 0x02, 0x03, 0x01, 0x00, 0x01,
        ];
        let pem = format!(
            "-----BEGIN RSA PUBLIC KEY-----\n{}\n-----END RSA PUBLIC KEY-----\n",
            base64::engine::general_purpose::STANDARD.encode(der)
        );
        let err = RsaPublicKeyEntry::from_pem(&pem).expect_err("small modulus must be rejected");
        assert!(
            matches!(err, ProtocolError::ProtocolViolation(_)),
            "{err:?}"
        );
    }
}
