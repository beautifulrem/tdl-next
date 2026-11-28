use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes::cipher::{KeyIvInit, StreamCipher};
use base64::Engine as _;
use grammers_crypto::{AuthKey, check_dh_prime, factorize, rsa};
use grammers_mtproto::{mtp, transport};
use grammers_mtsender::{Sender, SenderPoolHandle, ServerAddr, connect_with_auth};
use grammers_tl_types::{self as tl, Cursor, Deserializable, Serializable};
use num_bigint::BigUint;
use sha1::{Digest as _, Sha1};
use sha2::Sha256;
use tokio::sync::{Mutex, RwLock};

use crate::chunk::{MAX_DOWNLOAD_CHUNK_SIZE, ONE_MIB, validate_download_chunk};
use crate::error::ProtocolError;
use crate::fileref::to_input_file_location;
use crate::grammers_backend::{invoke_dc_with_timeout, tag_flood_dc};
use crate::lanes::MediaLanePool;
use crate::types::{CdnRedirectInfo, DownloadChunk, FileHashEntry, FileLocation, MediaLanePurpose};

type Aes256Ctr = ctr::Ctr128BE<aes::Aes256>;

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
    // Try PKCS#1 directly: SEQUENCE { INTEGER n, INTEGER e }
    if outer.first() == Some(&0x02) {
        return parse_pkcs1_seq(outer);
    }
    // Otherwise SPKI: SEQUENCE { SEQUENCE algId, BIT STRING { 0x00, PKCS#1 SEQUENCE } }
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

/// Decrypts an encrypted CDN file chunk using AES-256-CTR.
///
/// Per <https://core.telegram.org/cdn>: the last 4 bytes of `base_iv` (`iv[12..16]`)
/// are **replaced** (not added) with the big-endian 32-bit block counter `(offset / 16)`.
pub fn decrypt_cdn_chunk(
    key: &[u8; 32],
    base_iv: &[u8; 16],
    offset: u64,
    ciphertext: &[u8],
) -> Result<Vec<u8>, ProtocolError> {
    let mut plaintext = ciphertext.to_vec();
    decrypt_cdn_chunk_in_place(key, base_iv, offset, &mut plaintext)?;
    Ok(plaintext)
}

pub(crate) fn decrypt_cdn_chunk_in_place(
    key: &[u8; 32],
    base_iv: &[u8; 16],
    offset: u64,
    buf: &mut [u8],
) -> Result<(), ProtocolError> {
    if !offset.is_multiple_of(16) {
        return Err(ProtocolError::InvalidChunkSpec(format!(
            "CDN offset {offset} must be 16-byte block aligned"
        )));
    }
    let block_index = u32::try_from(offset / 16).map_err(|_| {
        ProtocolError::InvalidChunkSpec(format!(
            "CDN offset {offset} exceeds AES-CTR 32-bit block counter"
        ))
    })?;

    let mut iv = *base_iv;
    iv[12..16].copy_from_slice(&block_index.to_be_bytes());

    let mut cipher = Aes256Ctr::new(key.into(), &iv.into());
    cipher.apply_keystream(buf);
    Ok(())
}

/// Verifies decrypted CDN plaintext against Telegram `FileHash` SHA-256 blocks.
///
/// Returns `Err(ProtocolError::CdnHashMismatch)` on any mismatch or missing block coverage.
pub fn verify_cdn_hashes(
    offset: u64,
    plaintext: &[u8],
    hashes: &[FileHashEntry],
) -> Result<(), ProtocolError> {
    if plaintext.is_empty() {
        // Empty response is only valid past EOF where no FileHashEntry proves bytes exist at or after `offset`.
        if let Some(covering) = hashes
            .iter()
            .find(|h| h.limit > 0 && offset < h.offset.saturating_add(h.limit as u64))
        {
            return Err(ProtocolError::CdnHashMismatch {
                offset,
                limit: covering.limit as usize,
            });
        }
        return Ok(());
    }
    let Some(end) = offset.checked_add(plaintext.len() as u64) else {
        return Err(ProtocolError::CdnHashMismatch {
            offset,
            limit: plaintext.len(),
        });
    };

    // Check every byte in [offset, end) is covered and verified by a complete FileHash block.
    let mut covered_until = offset;
    let mut matching: Vec<&FileHashEntry> = hashes
        .iter()
        .filter(|h| {
            let h_end = h.offset.saturating_add(h.limit.max(0) as u64);
            h.limit > 0 && h_end > offset && h.offset < end
        })
        .collect();
    matching.sort_by_key(|h| (h.offset, h.limit));

    if matching.is_empty() {
        return Err(ProtocolError::CdnHashMismatch {
            offset,
            limit: plaintext.len(),
        });
    }

    for entry in matching {
        let h_end = entry.offset.saturating_add(entry.limit as u64);
        if entry.offset > covered_until {
            return Err(ProtocolError::CdnHashMismatch {
                offset: covered_until,
                limit: (entry.offset - covered_until) as usize,
            });
        }
        // Only full block hashes contained inside [offset, end] can be verified directly
        // from `plaintext`. Never advance `covered_until` for unverified partial blocks.
        if entry.offset >= offset && h_end <= end {
            let rel_start = (entry.offset - offset) as usize;
            let rel_end = (h_end - offset) as usize;
            let digest: [u8; 32] = Sha256::digest(&plaintext[rel_start..rel_end]).into();
            if digest != entry.hash {
                return Err(ProtocolError::CdnHashMismatch {
                    offset: entry.offset,
                    limit: entry.limit as usize,
                });
            }
            covered_until = covered_until.max(h_end);
        }
    }

    if covered_until < end {
        return Err(ProtocolError::CdnHashMismatch {
            offset: covered_until,
            limit: (end - covered_until) as usize,
        });
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HashCoverage {
    Complete {
        fetch_start: u64,
        fetch_end: u64,
    },
    Partial {
        fetch_start: u64,
        covered_until: u64,
    },
    Missing,
}

fn classify_hash_coverage(offset: u64, req_end: u64, hashes: &[FileHashEntry]) -> HashCoverage {
    let mut matching: Vec<&FileHashEntry> = hashes
        .iter()
        .filter(|h| {
            let h_end = h.offset.saturating_add(h.limit.max(0) as u64);
            h.limit > 0 && h_end > offset && h.offset < req_end
        })
        .collect();
    matching.sort_by_key(|h| (h.offset, h.limit));

    let Some(first) = matching.first() else {
        return HashCoverage::Missing;
    };
    if first.offset > offset {
        return HashCoverage::Missing;
    }

    let fetch_start = first.offset;
    let mut covered_until = fetch_start;
    for entry in matching {
        if entry.offset > covered_until {
            return HashCoverage::Missing;
        }
        let h_end = entry.offset.saturating_add(entry.limit as u64);
        covered_until = covered_until.max(h_end);
    }

    if covered_until >= req_end {
        HashCoverage::Complete {
            fetch_start,
            fetch_end: covered_until,
        }
    } else if covered_until > offset {
        HashCoverage::Partial {
            fetch_start,
            covered_until,
        }
    } else {
        HashCoverage::Missing
    }
}

fn merge_unique_hashes(hashes: &mut Vec<FileHashEntry>, incoming: Vec<FileHashEntry>) {
    for entry in incoming {
        if !hashes
            .iter()
            .any(|h| h.offset == entry.offset && h.limit == entry.limit && h.hash == entry.hash)
        {
            hashes.push(entry);
        }
    }
}

/// Splits `[fetch_start, fetch_end)` into `upload.getCdnFile` requests that strictly
/// satisfy `validate_download_chunk` (4 KiB / 1 MiB / `MAX_DOWNLOAD_CHUNK_SIZE`).
fn plan_cdn_fetch_subchunks(
    fetch_start: u64,
    fetch_end: u64,
) -> Result<Vec<(u64, i32)>, ProtocolError> {
    if fetch_start >= fetch_end {
        return Ok(Vec::new());
    }
    if !fetch_start.is_multiple_of(4096) {
        return Err(ProtocolError::CdnHashMismatch {
            offset: fetch_start,
            limit: (fetch_end - fetch_start).min(i32::MAX as u64) as usize,
        });
    }
    let mut out = Vec::new();
    let mut cur = fetch_start;
    while cur < fetch_end {
        let remaining = fetch_end - cur;
        let max_in_block = ONE_MIB - (cur % ONE_MIB);
        if !cur.is_multiple_of(4096) || max_in_block < 4096 {
            return Err(ProtocolError::CdnHashMismatch {
                offset: cur,
                limit: remaining.min(i32::MAX as u64) as usize,
            });
        }
        let limit_u64 = if remaining >= 4096 {
            let mut cand = MAX_DOWNLOAD_CHUNK_SIZE as u64;
            while cand > 4096 && (cand > remaining || cand > max_in_block) {
                cand /= 2;
            }
            cand
        } else {
            4096
        };
        let limit_i32 = limit_u64 as i32;
        if validate_download_chunk(cur, limit_i32, false).is_err() {
            return Err(ProtocolError::CdnHashMismatch {
                offset: cur,
                limit: limit_i32 as usize,
            });
        }
        out.push((cur, limit_i32));
        cur = cur.checked_add(limit_u64).ok_or_else(|| {
            ProtocolError::InvalidChunkSpec("CDN fetch cursor overflow".to_string())
        })?;
    }
    Ok(out)
}

type CdnSenderPoolKey = (i32, SocketAddr, Option<String>);
type CdnSender = Sender<transport::Full, mtp::Encrypted>;

const MAX_CACHED_CDN_TOKENS: usize = 64;

#[derive(Default)]
struct CdnHashCache {
    entries: HashMap<[u8; 32], Vec<FileHashEntry>>,
    order: VecDeque<[u8; 32]>,
}

impl CdnHashCache {
    fn seed_and_load(&mut self, key: [u8; 32], seed: &[FileHashEntry]) -> Vec<FileHashEntry> {
        if !self.entries.contains_key(&key) {
            while self.entries.len() >= MAX_CACHED_CDN_TOKENS {
                if let Some(evicted) = self.order.pop_front() {
                    self.entries.remove(&evicted);
                } else {
                    break;
                }
            }
            self.order.push_back(key);
        }
        let stored = self.entries.entry(key).or_default();
        if !seed.is_empty() {
            merge_unique_hashes(stored, seed.to_vec());
        }
        stored.clone()
    }

    fn merge_fetched(&mut self, key: [u8; 32], incoming: Vec<FileHashEntry>) -> Vec<FileHashEntry> {
        if !self.entries.contains_key(&key) {
            while self.entries.len() >= MAX_CACHED_CDN_TOKENS {
                if let Some(evicted) = self.order.pop_front() {
                    self.entries.remove(&evicted);
                } else {
                    break;
                }
            }
            self.order.push_back(key);
        }
        let stored = self.entries.entry(key).or_default();
        merge_unique_hashes(stored, incoming);
        stored.clone()
    }
}

enum CdnInvokeFailure {
    Invocation(grammers_mtsender::InvocationError),
    TimedOut(Duration),
}

/// Manages untrusted CDN DC connections, RSA+DH key exchange, AES-256-CTR decryption,
/// SHA-256 `FileHash` verification, `reuploadCdnFile`, and master-DC fallback.
pub(crate) struct CdnClient {
    api_id: i32,
    test_cdn_key: Option<Arc<RsaPublicKeyEntry>>,
    reconnect_timeout: Option<Duration>,
    cdn_keys: RwLock<HashMap<i32, Vec<Arc<RsaPublicKeyEntry>>>>,
    cdn_auth_keys: RwLock<HashMap<i32, [u8; 256]>>,
    cdn_init_locks: Mutex<HashMap<i32, Arc<Mutex<()>>>>,
    cdn_senders: Mutex<HashMap<CdnSenderPoolKey, Vec<CdnSender>>>,
    cdn_hash_cache: std::sync::Mutex<CdnHashCache>,
}

impl CdnClient {
    pub(crate) fn new(
        api_id: i32,
        test_cdn_key: Option<Arc<RsaPublicKeyEntry>>,
        reconnect_timeout: Option<Duration>,
    ) -> Self {
        Self {
            api_id,
            test_cdn_key,
            reconnect_timeout,
            cdn_keys: RwLock::new(HashMap::new()),
            cdn_auth_keys: RwLock::new(HashMap::new()),
            cdn_init_locks: Mutex::new(HashMap::new()),
            cdn_senders: Mutex::new(HashMap::new()),
            cdn_hash_cache: std::sync::Mutex::new(CdnHashCache::default()),
        }
    }

    pub(crate) async fn clear_senders(&self) {
        self.cdn_senders.lock().await.clear();
    }

    async fn ensure_cdn_keys(
        &self,
        main_handle: &SenderPoolHandle,
        home_dc: i32,
        cdn_dc_id: i32,
    ) -> Result<Vec<Arc<RsaPublicKeyEntry>>, ProtocolError> {
        {
            let guard = self.cdn_keys.read().await;
            if let Some(keys) = guard.get(&cdn_dc_id)
                && !keys.is_empty()
            {
                return Ok(keys.clone());
            }
        }

        let tl::enums::CdnConfig::Config(cfg) = invoke_dc_with_timeout(
            main_handle,
            home_dc,
            &tl::functions::help::GetCdnConfig {},
            self.reconnect_timeout,
        )
        .await
        .map_err(|e| tag_flood_dc(e, home_dc))?;

        let mut map: HashMap<i32, Vec<Arc<RsaPublicKeyEntry>>> = HashMap::new();
        for tl::enums::CdnPublicKey::Key(pk) in cfg.public_keys {
            if let Ok(parsed) = RsaPublicKeyEntry::from_pem(&pk.public_key) {
                map.entry(pk.dc_id).or_default().push(Arc::new(parsed));
            }
        }
        if let Some(ref test_key) = self.test_cdn_key {
            let entry = map.entry(cdn_dc_id).or_default();
            if !entry.iter().any(|k| k.fingerprint == test_key.fingerprint) {
                entry.push(Arc::clone(test_key));
            }
        }

        let mut guard = self.cdn_keys.write().await;
        for (dc, keys) in map {
            guard.insert(dc, keys);
        }

        guard.get(&cdn_dc_id).cloned().ok_or_else(|| {
            ProtocolError::ProtocolViolation(format!("no CDN RSA public keys for DC {cdn_dc_id}"))
        })
    }

    async fn dc_lock(&self, cdn_dc_id: i32) -> Arc<Mutex<()>> {
        let mut locks = self.cdn_init_locks.lock().await;
        Arc::clone(
            locks
                .entry(cdn_dc_id)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    async fn get_or_generate_auth_key(
        &self,
        main_handle: &SenderPoolHandle,
        home_dc: i32,
        cdn_dc_id: i32,
        cdn_addr: SocketAddr,
        proxy_url: Option<&str>,
    ) -> Result<[u8; 256], ProtocolError> {
        {
            let guard = self.cdn_auth_keys.read().await;
            if let Some(&key) = guard.get(&cdn_dc_id) {
                return Ok(key);
            }
        }

        let dc_lock = self.dc_lock(cdn_dc_id).await;
        let _guard = dc_lock.lock().await;
        {
            let guard = self.cdn_auth_keys.read().await;
            if let Some(&key) = guard.get(&cdn_dc_id) {
                return Ok(key);
            }
        }

        let keys = self
            .ensure_cdn_keys(main_handle, home_dc, cdn_dc_id)
            .await?;
        let server_addr = make_server_addr(cdn_addr, proxy_url);
        let auth_key = generate_auth_key_with_rsa(server_addr, &keys, self.reconnect_timeout)
            .await
            .map_err(|e| tag_flood_dc(e, cdn_dc_id))?;

        self.cdn_auth_keys.write().await.insert(cdn_dc_id, auth_key);
        Ok(auth_key)
    }

    /// Downloads, decrypts, and SHA-256 verifies a CDN chunk, handling
    /// `cdnFileReuploadNeeded`, missing `FileHash`es, and automatic fallback to
    /// the master DC on hash mismatch or CDN token errors.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn fetch_cdn_chunk_with_fallback(
        &self,
        main_handle: &SenderPoolHandle,
        lane_pool: &MediaLanePool,
        home_dc: i32,
        redirect: &CdnRedirectInfo,
        master_dc_id: i32,
        cdn_addr: SocketAddr,
        proxy_url: Option<&str>,
        offset: u64,
        limit: i32,
        precise: bool,
    ) -> Result<DownloadChunk, ProtocolError> {
        validate_download_chunk(offset, limit, precise)?;

        match self
            .try_cdn_fetch(
                main_handle,
                lane_pool,
                home_dc,
                redirect,
                master_dc_id,
                cdn_addr,
                proxy_url,
                offset,
                limit,
            )
            .await
        {
            Ok(chunk) => Ok(chunk),
            Err(err @ ProtocolError::CdnHashMismatch { .. })
            | Err(err @ ProtocolError::ProtocolViolation(_)) => {
                // Fall back to master DC if a FileLocation is attached; otherwise surface the error.
                if let Some(ref loc) = redirect.location {
                    tracing::warn!(
                        dc_id = redirect.dc_id,
                        master_dc_id,
                        offset,
                        error = %err,
                        "CDN verification/token failed; falling back to master DC"
                    );
                    fetch_from_master_dc(lane_pool, master_dc_id, loc, offset, limit, precise).await
                } else {
                    Err(err)
                }
            }
            Err(err) => Err(err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn try_cdn_fetch(
        &self,
        main_handle: &SenderPoolHandle,
        lane_pool: &MediaLanePool,
        home_dc: i32,
        redirect: &CdnRedirectInfo,
        master_dc_id: i32,
        cdn_addr: SocketAddr,
        proxy_url: Option<&str>,
        offset: u64,
        limit: i32,
    ) -> Result<DownloadChunk, ProtocolError> {
        let token_key: [u8; 32] = Sha256::digest(&redirect.file_token).into();
        let mut hashes = self
            .cdn_hash_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .seed_and_load(token_key, &redirect.file_hashes);
        let mut queried_hashes = false;
        let req_end = offset.checked_add(limit as u64).ok_or_else(|| {
            ProtocolError::InvalidChunkSpec("CDN request end overflow".to_string())
        })?;

        let mut force_fresh = false;
        for attempt in 0..3 {
            // Query upload.getCdnFileHashes on the master DC first if `hashes` does not already
            // cover [offset, req_end), so we know the exact FileHash block boundaries before
            // fetching from the untrusted CDN DC.
            let mut coverage = classify_hash_coverage(offset, req_end, &hashes);
            if !queried_hashes && !matches!(coverage, HashCoverage::Complete { .. }) {
                let query_offset = match coverage {
                    HashCoverage::Partial { covered_until, .. } => covered_until,
                    HashCoverage::Missing | HashCoverage::Complete { .. } => offset,
                };
                let query_offset_i64 = i64::try_from(query_offset).map_err(|_| {
                    ProtocolError::InvalidChunkSpec(format!(
                        "offset {query_offset} exceeds i64::MAX"
                    ))
                })?;
                let fetched = invoke_master_dc(
                    lane_pool,
                    master_dc_id,
                    &tl::functions::upload::GetCdnFileHashes {
                        file_token: redirect.file_token.clone(),
                        offset: query_offset_i64,
                    },
                )
                .await?;
                queried_hashes = true;
                hashes = self
                    .cdn_hash_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .merge_fetched(token_key, convert_tl_hashes(fetched));
                coverage = classify_hash_coverage(offset, req_end, &hashes);
            }

            let (fetch_start, fetch_end, subchunks) = match coverage {
                HashCoverage::Complete {
                    fetch_start,
                    fetch_end,
                } => (
                    fetch_start,
                    fetch_end,
                    plan_cdn_fetch_subchunks(fetch_start, fetch_end)?,
                ),
                HashCoverage::Partial {
                    fetch_start,
                    covered_until,
                } => (
                    fetch_start,
                    covered_until,
                    plan_cdn_fetch_subchunks(fetch_start, covered_until)?,
                ),
                HashCoverage::Missing => {
                    // Hashes may be unavailable until `reuploadCdnFile` completes; probe the
                    // requested chunk on CDN so `CdnFile::ReuploadNeeded` can supply hashes,
                    // or `verify_cdn_hashes` will fail closed if `CdnFile::File` is returned.
                    (offset, req_end, vec![(offset, limit)])
                }
            };

            let pool_key: CdnSenderPoolKey =
                (redirect.dc_id, cdn_addr, proxy_url.map(str::to_owned));
            let pooled = if force_fresh {
                force_fresh = false;
                None
            } else {
                let mut pool = self.cdn_senders.lock().await;
                pool.get_mut(&pool_key).and_then(Vec::pop)
            };
            let (mut sender, mut initialized) = if let Some(s) = pooled {
                (s, true)
            } else {
                let auth_key = self
                    .get_or_generate_auth_key(
                        main_handle,
                        home_dc,
                        redirect.dc_id,
                        cdn_addr,
                        proxy_url,
                    )
                    .await?;
                let server_addr = make_server_addr(cdn_addr, proxy_url);

                let connect_fut = connect_with_auth(transport::Full::new(), server_addr, auth_key);
                let s = match self.reconnect_timeout.filter(|d| !d.is_zero()) {
                    Some(dur) => tokio::time::timeout(dur, connect_fut)
                        .await
                        .map_err(|_| {
                            ProtocolError::TransientDisconnect(format!(
                                "CDN DC {} connect timed out after {dur:?}",
                                redirect.dc_id
                            ))
                        })?
                        .map_err(|e| ProtocolError::TransientDisconnect(e.to_string()))?,
                    None => connect_fut
                        .await
                        .map_err(|e| ProtocolError::TransientDisconnect(e.to_string()))?,
                };
                (s, false)
            };
            let was_reused = initialized;

            let single_subchunk = subchunks.len() == 1;
            let mut full_plaintext = Vec::new();
            let mut retry_needed = false;
            let mut keep_sender = true;

            for (sub_offset, sub_limit) in subchunks {
                let sub_offset_i64 = i64::try_from(sub_offset).map_err(|_| {
                    ProtocolError::InvalidChunkSpec(format!("offset {sub_offset} exceeds i64::MAX"))
                })?;
                let get_cdn_req = tl::functions::upload::GetCdnFile {
                    file_token: redirect.file_token.clone(),
                    offset: sub_offset_i64,
                    limit: sub_limit,
                };
                let invoke_res = if !initialized {
                    // Wrap the first RPC on a fresh connection in InvokeWithLayer(InitConnection(...))
                    // with minimal generic fields and zero user info per core.telegram.org/cdn.
                    let wrapped = tl::functions::InvokeWithLayer {
                        layer: tl::LAYER,
                        query: tl::functions::InitConnection {
                            api_id: self.api_id,
                            device_model: "TDL".to_string(),
                            system_version: "1.0".to_string(),
                            app_version: env!("CARGO_PKG_VERSION").to_string(),
                            system_lang_code: "en".to_string(),
                            lang_pack: String::new(),
                            lang_code: "en".to_string(),
                            proxy: None,
                            params: None,
                            query: get_cdn_req,
                        },
                    };
                    let invoke_fut = sender.invoke(&wrapped);
                    match self.reconnect_timeout.filter(|d| !d.is_zero()) {
                        Some(dur) => match tokio::time::timeout(dur, invoke_fut).await {
                            Ok(res) => res.map_err(CdnInvokeFailure::Invocation),
                            Err(_) => Err(CdnInvokeFailure::TimedOut(dur)),
                        },
                        None => invoke_fut.await.map_err(CdnInvokeFailure::Invocation),
                    }
                } else {
                    let invoke_fut = sender.invoke(&get_cdn_req);
                    match self.reconnect_timeout.filter(|d| !d.is_zero()) {
                        Some(dur) => match tokio::time::timeout(dur, invoke_fut).await {
                            Ok(res) => res.map_err(CdnInvokeFailure::Invocation),
                            Err(_) => Err(CdnInvokeFailure::TimedOut(dur)),
                        },
                        None => invoke_fut.await.map_err(CdnInvokeFailure::Invocation),
                    }
                };

                let cdn_resp = match invoke_res {
                    Ok(resp) => {
                        initialized = true;
                        resp
                    }
                    Err(CdnInvokeFailure::Invocation(
                        grammers_mtsender::InvocationError::Transport(
                            transport::Error::BadStatus { status: 404 },
                        ),
                    ))
                    | Err(CdnInvokeFailure::Invocation(
                        grammers_mtsender::InvocationError::Deserialize(
                            mtp::DeserializeError::Transport(transport::Error::BadStatus {
                                status: 404,
                            }),
                        ),
                    )) => {
                        // -404: CDN DC evicted auth key; clear cached senders & key and regenerate.
                        self.cdn_senders.lock().await.remove(&pool_key);
                        self.cdn_auth_keys.write().await.remove(&redirect.dc_id);
                        keep_sender = false;
                        force_fresh = true;
                        if attempt < 2 {
                            retry_needed = true;
                            break;
                        }
                        return Err(ProtocolError::TransientDisconnect(
                            "CDN auth key rejected (-404)".to_string(),
                        ));
                    }
                    Err(err) => {
                        keep_sender = false;
                        let mapped = match err {
                            CdnInvokeFailure::Invocation(e) => tag_flood_dc(
                                ProtocolError::from_invocation_error(e),
                                redirect.dc_id,
                            ),
                            CdnInvokeFailure::TimedOut(dur) => {
                                ProtocolError::TransientDisconnect(format!(
                                    "CDN DC {} request timed out after {dur:?}",
                                    redirect.dc_id
                                ))
                            }
                        };
                        if was_reused
                            && attempt < 2
                            && matches!(mapped, ProtocolError::TransientDisconnect(_))
                        {
                            force_fresh = true;
                            retry_needed = true;
                            break;
                        }
                        return Err(mapped);
                    }
                };

                match cdn_resp {
                    tl::enums::upload::CdnFile::ReuploadNeeded(needed) => {
                        let reup = invoke_master_dc(
                            lane_pool,
                            master_dc_id,
                            &tl::functions::upload::ReuploadCdnFile {
                                file_token: redirect.file_token.clone(),
                                request_token: needed.request_token,
                            },
                        )
                        .await?;
                        hashes = self
                            .cdn_hash_cache
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .merge_fetched(token_key, convert_tl_hashes(reup));
                        retry_needed = true;
                        break;
                    }
                    tl::enums::upload::CdnFile::File(file) => {
                        let mut plaintext = file.bytes;
                        decrypt_cdn_chunk_in_place(
                            &redirect.encryption_key,
                            &redirect.encryption_iv,
                            sub_offset,
                            &mut plaintext,
                        )?;
                        let reached_eof = plaintext.len() < sub_limit as usize;
                        if single_subchunk && full_plaintext.is_empty() {
                            full_plaintext = plaintext;
                        } else {
                            full_plaintext.extend_from_slice(&plaintext);
                        }
                        if reached_eof {
                            break;
                        }
                    }
                }
            }

            if retry_needed {
                if initialized && keep_sender {
                    let mut pool = self.cdn_senders.lock().await;
                    let entry = pool.entry(pool_key).or_default();
                    if entry.len() < 16 {
                        entry.push(sender);
                    }
                }
                continue;
            }

            if keep_sender {
                let mut pool = self.cdn_senders.lock().await;
                let entry = pool.entry(pool_key).or_default();
                if entry.len() < 16 {
                    entry.push(sender);
                }
            }

            let max_expected_len = (fetch_end - fetch_start) as usize;
            if full_plaintext.len() > max_expected_len {
                full_plaintext.truncate(max_expected_len);
            }

            // Verify every enclosing FileHash block's SHA-256 (never skip partial blocks).
            verify_cdn_hashes(fetch_start, &full_plaintext, &hashes)?;

            // Reject premature block-aligned truncation when FileHash entries prove more bytes exist.
            if matches!(
                coverage,
                HashCoverage::Complete { .. } | HashCoverage::Partial { .. }
            ) && full_plaintext.len() < max_expected_len
            {
                return Err(ProtocolError::CdnHashMismatch {
                    offset: fetch_start + full_plaintext.len() as u64,
                    limit: max_expected_len - full_plaintext.len(),
                });
            }

            // Fail closed if HashCoverage::Missing and the untrusted CDN returned an empty
            // CdnFile::File instead of ReuploadNeeded (even if earlier blocks had hashes).
            if matches!(coverage, HashCoverage::Missing) && full_plaintext.is_empty() {
                return Err(ProtocolError::CdnHashMismatch {
                    offset: fetch_start,
                    limit: limit as usize,
                });
            }

            let rel_start = (offset - fetch_start) as usize;
            if rel_start >= full_plaintext.len() {
                return Ok(DownloadChunk {
                    offset,
                    bytes: Vec::new(),
                    file_type: "cdn".to_string(),
                    mtime: 0,
                });
            }
            let rel_end = ((req_end - fetch_start) as usize).min(full_plaintext.len());
            full_plaintext.truncate(rel_end);
            if rel_start > 0 {
                full_plaintext.drain(..rel_start);
            }
            return Ok(DownloadChunk {
                offset,
                bytes: full_plaintext,
                file_type: "cdn".to_string(),
                mtime: 0,
            });
        }

        Err(ProtocolError::TransientDisconnect(
            "CDN download exhausted retry attempts".to_string(),
        ))
    }
}

async fn invoke_master_dc<R: tl::RemoteCall>(
    lane_pool: &MediaLanePool,
    master_dc_id: i32,
    req: &R,
) -> Result<R::Return, ProtocolError> {
    let (_lane, lease) = lane_pool
        .acquire_lane(master_dc_id, MediaLanePurpose::Download)
        .await?;
    lane_pool
        .invoke_on_lease(&lease, req)
        .await
        .map_err(|e| tag_flood_dc(e, master_dc_id))
}

async fn fetch_from_master_dc(
    lane_pool: &MediaLanePool,
    master_dc_id: i32,
    location: &FileLocation,
    offset: u64,
    limit: i32,
    precise: bool,
) -> Result<DownloadChunk, ProtocolError> {
    let offset_i64 = i64::try_from(offset).map_err(|_| {
        ProtocolError::InvalidChunkSpec(format!("offset {offset} exceeds i64::MAX"))
    })?;
    let tl_loc = to_input_file_location(location)?;
    let req = tl::functions::upload::GetFile {
        precise,
        cdn_supported: false,
        location: tl_loc,
        offset: offset_i64,
        limit,
    };
    let resp = invoke_master_dc(lane_pool, master_dc_id, &req).await?;
    match resp {
        tl::enums::upload::File::File(f) => Ok(DownloadChunk {
            offset,
            bytes: f.bytes,
            file_type: format!("{:?}", f.r#type),
            mtime: f.mtime,
        }),
        tl::enums::upload::File::CdnRedirect(r) => Err(ProtocolError::ProtocolViolation(format!(
            "master DC returned unexpected nested CDN redirect to DC {}",
            r.dc_id
        ))),
    }
}

pub(crate) fn convert_tl_hashes(raw: Vec<tl::enums::FileHash>) -> Vec<FileHashEntry> {
    raw.into_iter()
        .filter_map(|tl::enums::FileHash::Hash(h)| {
            let hash: [u8; 32] = h.hash.try_into().ok()?;
            Some(FileHashEntry {
                offset: u64::try_from(h.offset).ok()?,
                limit: h.limit,
                hash,
            })
        })
        .collect()
}

pub(crate) fn make_server_addr(addr: SocketAddr, proxy_url: Option<&str>) -> ServerAddr {
    match proxy_url {
        Some(proxy) => ServerAddr::Proxied {
            address: addr,
            proxy: proxy.to_string(),
        },
        None => ServerAddr::Tcp { address: addr },
    }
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
    session.set_auth_key(dc_id, auth_key);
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
) -> Result<[u8; 256], ProtocolError> {
    let neg_dc = -dc_id.saturating_abs();
    let step_timeout = Some(
        timeout
            .filter(|d| !d.is_zero())
            .map_or(Duration::from_secs(10), |d| d.min(Duration::from_secs(10))),
    );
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
) -> Result<[u8; 256], ProtocolError> {
    generate_auth_key_with_rsa_inner(addr, keys, None, timeout).await
}

async fn dh_step_with_timeout<T, F>(timeout: Option<Duration>, fut: F) -> Result<T, ProtocolError>
where
    F: std::future::Future<Output = T>,
{
    match timeout.filter(|d| !d.is_zero()) {
        Some(dur) => tokio::time::timeout(dur, fut).await.map_err(|_| {
            ProtocolError::TransientDisconnect(format!(
                "DH auth key generation timed out after {dur:?}"
            ))
        }),
        None => Ok(fut.await),
    }
}

async fn generate_auth_key_with_rsa_inner(
    addr: ServerAddr,
    keys: &[Arc<RsaPublicKeyEntry>],
    pq_dc: Option<i32>,
    timeout: Option<Duration>,
) -> Result<[u8; 256], ProtocolError> {
    let mut sender = dh_step_with_timeout(
        timeout,
        Sender::connect(transport::Full::new(), mtp::Plain::new(), addr),
    )
    .await?
    .map_err(|e| ProtocolError::TransientDisconnect(format!("CDN TCP connect failed: {e}")))?;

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
    if res_pq.pq.len() != 8 {
        return Err(ProtocolError::ProtocolViolation(
            "CDN ResPq invalid pq length".to_string(),
        ));
    }
    let mut pq_buf = [0u8; 8];
    pq_buf.copy_from_slice(&res_pq.pq);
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

    let mut rand_step2 = [0u8; 32 + 224];
    getrandom::fill(&mut rand_step2)
        .map_err(|e| ProtocolError::ProtocolViolation(format!("RNG failed: {e}")))?;
    let mut new_nonce = [0u8; 32];
    new_nonce.copy_from_slice(&rand_step2[..32]);
    let mut rsa_rand = [0u8; 224];
    rsa_rand.copy_from_slice(&rand_step2[32..]);

    let p_bytes = trim_leading_zeros(&p.to_be_bytes()).to_vec();
    let q_bytes = trim_leading_zeros(&q.to_be_bytes()).to_vec();
    let pq_inner = match pq_dc {
        Some(dc) => tl::enums::PQInnerData::Dc(tl::types::PQInnerDataDc {
            pq: pq.to_be_bytes().to_vec(),
            p: p_bytes.clone(),
            q: q_bytes.clone(),
            nonce,
            server_nonce: res_pq.server_nonce,
            new_nonce,
            dc,
        })
        .to_bytes(),
        None => tl::enums::PQInnerData::Data(tl::types::PQInnerData {
            pq: pq.to_be_bytes().to_vec(),
            p: p_bytes.clone(),
            q: q_bytes.clone(),
            nonce,
            server_nonce: res_pq.server_nonce,
            new_nonce,
        })
        .to_bytes(),
    };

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

    let mut dh_ok = match dh_params {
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

    let (aes_key, aes_iv) =
        grammers_crypto::generate_key_data_from_nonce(&res_pq.server_nonce, &new_nonce);
    grammers_crypto::aes::ige_decrypt(&mut dh_ok.encrypted_answer, &aes_key, &aes_iv);
    let plain_answer = dh_ok.encrypted_answer;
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
    if plain_answer[..20] != expected_hash {
        return Err(ProtocolError::ProtocolViolation(
            "CDN DH answer SHA1 mismatch".to_string(),
        ));
    }
    if inner.nonce != nonce || inner.server_nonce != res_pq.server_nonce {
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

    let mut rand_step3 = [0u8; 256 + 16];
    getrandom::fill(&mut rand_step3)
        .map_err(|e| ProtocolError::ProtocolViolation(format!("RNG failed: {e}")))?;
    let b = BigUint::from_bytes_be(&rand_step3[..256]);
    let g_b = g.modpow(&b, &dh_prime);
    if g_b <= safety_low || g_b >= safety_high {
        return Err(ProtocolError::ProtocolViolation(
            "CDN g_b out of safe range".to_string(),
        ));
    }
    let gab = g_a.modpow(&b, &dh_prime);

    let client_inner = tl::enums::ClientDhInnerData::Data(tl::types::ClientDhInnerData {
        nonce,
        server_nonce: res_pq.server_nonce,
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
    grammers_crypto::aes::ige_encrypt(&mut client_buf, &aes_key, &aes_iv);

    let _now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();

    let answer = dh_step_with_timeout(
        timeout,
        sender.invoke(&tl::functions::SetClientDhParams {
            nonce,
            server_nonce: res_pq.server_nonce,
            encrypted_data: client_buf,
        }),
    )
    .await?
    .map_err(ProtocolError::from_invocation_error)?;

    let mut key_bytes = [0u8; 256];
    let gab_bytes = gab.to_bytes_be();
    if gab_bytes.len() > 256 {
        return Err(ProtocolError::ProtocolViolation(
            "CDN DH key exceeds 256 bytes".to_string(),
        ));
    }
    key_bytes[256 - gab_bytes.len()..].copy_from_slice(&gab_bytes);
    let auth_key = AuthKey::from_bytes(key_bytes);

    match answer {
        tl::enums::SetClientDhParamsAnswer::DhGenOk(ok) => {
            if ok.nonce != nonce || ok.server_nonce != res_pq.server_nonce {
                return Err(ProtocolError::ProtocolViolation(
                    "CDN DhGenOk nonce mismatch".to_string(),
                ));
            }
            let expected = auth_key.calc_new_nonce_hash(&new_nonce, 1);
            if ok.new_nonce_hash1 != expected {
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
    use super::*;

    #[test]
    fn aes_ctr_replaces_last_4_bytes_with_block_counter() {
        let key = [0x11u8; 32];
        // Deliberately non-zero last 4 bytes! If someone wrongly added instead of replacing,
        // decryption at offset > 0 would fail.
        let base_iv = [
            0xaa, 0xbb, 0xcc, 0xdd, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x99, 0x88,
            0x77, 0x66,
        ];
        let offset = 4096u64;
        let expected_block = (offset / 16) as u32;
        let mut expected_iv = base_iv;
        expected_iv[12..16].copy_from_slice(&expected_block.to_be_bytes());

        let plaintext = vec![0x5au8; 4096];
        let mut ciphertext = plaintext.clone();
        let mut enc = Aes256Ctr::new(&key.into(), &expected_iv.into());
        enc.apply_keystream(&mut ciphertext);

        let decrypted =
            decrypt_cdn_chunk(&key, &base_iv, offset, &ciphertext).expect("decrypt chunk");
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn verify_cdn_hashes_detects_single_bit_tamper() {
        let data = vec![0x33u8; 8192];
        let hash: [u8; 32] = Sha256::digest(&data).into();
        let entries = vec![FileHashEntry {
            offset: 0,
            limit: 8192,
            hash,
        }];
        assert!(verify_cdn_hashes(0, &data, &entries).is_ok());

        let mut tampered = data;
        tampered[4000] ^= 0x01;
        assert!(matches!(
            verify_cdn_hashes(0, &tampered, &entries),
            Err(ProtocolError::CdnHashMismatch {
                offset: 0,
                limit: 8192
            })
        ));
    }

    #[test]
    fn verify_cdn_hashes_rejects_sub_block_and_straddling_ranges() {
        let block0 = vec![0x11u8; 131_072];
        let block1 = vec![0x22u8; 131_072];
        let hashes_128k = vec![
            FileHashEntry {
                offset: 0,
                limit: 131_072,
                hash: Sha256::digest(&block0).into(),
            },
            FileHashEntry {
                offset: 131_072,
                limit: 131_072,
                hash: Sha256::digest(&block1).into(),
            },
        ];

        // Even untampered sub-block bytes cannot be cryptographically verified against a 128 KiB hash.
        assert!(verify_cdn_hashes(0, &block0[..65_536], &hashes_128k).is_err());

        let mut corrupted_64k = block0[..65_536].to_vec();
        corrupted_64k[100] ^= 0xff;
        assert!(verify_cdn_hashes(0, &corrupted_64k, &hashes_128k).is_err());

        let mut corrupted_128k = Vec::with_capacity(131_072);
        corrupted_128k.extend_from_slice(&block0[65_536..]);
        corrupted_128k.extend_from_slice(&block1[..65_536]);
        corrupted_128k[10] ^= 0xff;
        assert!(verify_cdn_hashes(65_536, &corrupted_128k, &hashes_128k).is_err());
    }

    #[test]
    fn plan_cdn_fetch_subchunks_respects_512kib_and_1mib_bounds() {
        // 5 x 128 KiB blocks = 640 KiB > MAX_DOWNLOAD_CHUNK_SIZE (512 KiB)
        let subchunks = plan_cdn_fetch_subchunks(0, 655_360).expect("plan");
        assert_eq!(subchunks, vec![(0, 524_288), (524_288, 131_072)]);
        for (off, lim) in subchunks {
            assert!(validate_download_chunk(off, lim, false).is_ok());
        }

        // Straddling 1 MiB boundary across two 128 KiB blocks
        let cross = plan_cdn_fetch_subchunks(917_504, 1_179_648).expect("cross");
        assert_eq!(cross, vec![(917_504, 131_072), (1_048_576, 131_072)]);
        for (off, lim) in cross {
            assert!(validate_download_chunk(off, lim, false).is_ok());
        }

        // Non-4KiB-aligned fetch_start or <4KiB remainder before 1 MiB boundary yields CdnHashMismatch
        assert!(matches!(
            plan_cdn_fetch_subchunks(10_000, 20_000),
            Err(ProtocolError::CdnHashMismatch {
                offset: 10_000,
                limit: 10_000
            })
        ));
        assert!(plan_cdn_fetch_subchunks(1_044_480, 1_049_000).is_ok());
        assert!(matches!(
            plan_cdn_fetch_subchunks(1_046_000, 1_049_000),
            Err(ProtocolError::CdnHashMismatch {
                offset: 1_046_000,
                ..
            })
        ));
    }

    #[test]
    fn verify_cdn_hashes_rejects_empty_plaintext_when_covered_and_allows_past_eof() {
        let block0 = vec![0x11u8; 131_072];
        let block1 = vec![0x22u8; 131_072];
        let hash0 = FileHashEntry {
            offset: 0,
            limit: 131_072,
            hash: Sha256::digest(&block0).into(),
        };
        let hash1 = FileHashEntry {
            offset: 131_072,
            limit: 131_072,
            hash: Sha256::digest(&block1).into(),
        };
        let hashes_128k_0_only = vec![hash0.clone()];
        let hashes_128k = vec![hash0, hash1];

        // Empty slice at covered offsets must fail closed with CdnHashMismatch.
        assert!(matches!(
            verify_cdn_hashes(0, &[], &hashes_128k),
            Err(ProtocolError::CdnHashMismatch {
                offset: 0,
                limit: 131_072
            })
        ));
        assert!(matches!(
            verify_cdn_hashes(65_536, &[], &hashes_128k_0_only),
            Err(ProtocolError::CdnHashMismatch {
                offset: 65_536,
                limit: 131_072
            })
        ));

        // Empty slice past covered FileHash entries (legitimate EOF) is allowed.
        assert!(verify_cdn_hashes(131_072, &[], &hashes_128k_0_only).is_ok());
        assert!(verify_cdn_hashes(262_144, &[], &hashes_128k).is_ok());
        assert!(verify_cdn_hashes(0, &[], &[]).is_ok());
    }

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

    #[test]
    fn cdn_hash_cache_reuses_fetched_ranges_and_bounds_entries() {
        let mut cache = CdnHashCache::default();
        let token_key = [0x42u8; 32];
        let seed = vec![FileHashEntry {
            offset: 0,
            limit: 131_072,
            hash: [0x11u8; 32],
        }];
        let loaded = cache.seed_and_load(token_key, &seed);
        assert_eq!(loaded.len(), 1);

        let fetched = vec![FileHashEntry {
            offset: 131_072,
            limit: 131_072,
            hash: [0x22u8; 32],
        }];
        let merged = cache.merge_fetched(token_key, fetched);
        assert_eq!(merged.len(), 2);

        // Subsequent chunk for the same token sees both ranges without re-querying.
        let reloaded = cache.seed_and_load(token_key, &seed);
        assert_eq!(reloaded.len(), 2);

        // Evicts oldest token once MAX_CACHED_CDN_TOKENS is reached.
        for idx in 0..MAX_CACHED_CDN_TOKENS {
            let mut k = [0u8; 32];
            k[0] = (idx as u8).wrapping_add(1);
            k[1] = 0x99;
            let _ = cache.seed_and_load(k, &seed);
        }
        assert_eq!(cache.entries.len(), MAX_CACHED_CDN_TOKENS);
        assert!(!cache.entries.contains_key(&token_key));
    }
}
