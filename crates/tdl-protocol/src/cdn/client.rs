use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use grammers_mtproto::{mtp, transport};
use grammers_mtsender::{Sender, SenderPoolHandle, ServerAddr, connect_with_auth};
use grammers_tl_types as tl;
use sha2::{Digest as _, Sha256};
use tokio::sync::{Mutex, RwLock};
use zeroize::Zeroizing;

use super::dh_rsa::{RsaPublicKeyEntry, generate_auth_key_with_rsa};
use super::verify::{
    HashCoverage, classify_hash_coverage, decrypt_cdn_chunk_in_place, merge_authoritative_hashes,
    plan_cdn_fetch_subchunks, verify_cdn_hashes,
};
use crate::chunk::validate_download_chunk;
use crate::error::ProtocolError;
use crate::fileref::to_input_file_location;
use crate::grammers_backend::{invoke_dc_with_timeout, tag_flood_dc};
use crate::lanes::MediaLanePool;
use crate::timeout::with_timeout;
use crate::types::{CdnRedirectInfo, DownloadChunk, FileHashEntry, FileLocation};

type CdnSenderPoolKey = (i32, SocketAddr, Option<String>);
type CdnSender = Sender<transport::Full, mtp::Encrypted>;

const MAX_CACHED_CDN_TOKENS: usize = 64;

#[derive(Default)]
struct CdnHashCache {
    entries: HashMap<[u8; 32], Arc<Vec<FileHashEntry>>>,
    order: VecDeque<[u8; 32]>,
}

impl CdnHashCache {
    fn touch_existing(&mut self, key: &[u8; 32]) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
            self.order.push_back(*key);
        }
    }

    fn ensure_slot(&mut self, key: [u8; 32]) {
        if self.entries.contains_key(&key) {
            self.touch_existing(&key);
        } else {
            while self.entries.len() >= MAX_CACHED_CDN_TOKENS {
                if let Some(evicted) = self.order.pop_front() {
                    self.entries.remove(&evicted);
                } else {
                    break;
                }
            }
            self.order.push_back(key);
        }
    }

    fn seed_and_load(&mut self, key: [u8; 32], seed: &[FileHashEntry]) -> Arc<Vec<FileHashEntry>> {
        if let Some(existing) = self.entries.get(&key).cloned() {
            self.touch_existing(&key);
            return existing;
        }
        self.ensure_slot(key);
        let mut initial = Vec::with_capacity(seed.len());
        if !seed.is_empty() {
            merge_authoritative_hashes(&mut initial, seed.iter().cloned());
        }
        let arc = Arc::new(initial);
        self.entries.insert(key, Arc::clone(&arc));
        arc
    }

    fn merge_fetched(
        &mut self,
        key: [u8; 32],
        incoming: Vec<FileHashEntry>,
    ) -> Arc<Vec<FileHashEntry>> {
        self.ensure_slot(key);
        let entry = self
            .entries
            .entry(key)
            .or_insert_with(|| Arc::new(Vec::new()));
        if !incoming.is_empty() {
            merge_authoritative_hashes(Arc::make_mut(entry), incoming);
        }
        Arc::clone(entry)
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
    cdn_auth_keys: RwLock<HashMap<i32, Zeroizing<[u8; 256]>>>,
    cdn_init_locks: crate::dc_locks::DcLocks,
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
            cdn_init_locks: crate::dc_locks::DcLocks::new(),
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
        force_refresh: bool,
    ) -> Result<Vec<Arc<RsaPublicKeyEntry>>, ProtocolError> {
        if !force_refresh {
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

    async fn get_or_generate_auth_key(
        &self,
        main_handle: &SenderPoolHandle,
        home_dc: i32,
        cdn_dc_id: i32,
        cdn_addr: SocketAddr,
        proxy_url: Option<&str>,
    ) -> Result<Zeroizing<[u8; 256]>, ProtocolError> {
        {
            let guard = self.cdn_auth_keys.read().await;
            if let Some(key) = guard.get(&cdn_dc_id) {
                return Ok(key.clone());
            }
        }

        let _guard = self.cdn_init_locks.lock(cdn_dc_id).await;
        {
            let guard = self.cdn_auth_keys.read().await;
            if let Some(key) = guard.get(&cdn_dc_id) {
                return Ok(key.clone());
            }
        }

        let keys = self
            .ensure_cdn_keys(main_handle, home_dc, cdn_dc_id, false)
            .await?;
        let server_addr = make_server_addr(cdn_addr, proxy_url);
        let auth_key =
            match generate_auth_key_with_rsa(server_addr.clone(), &keys, self.reconnect_timeout)
                .await
            {
                Ok(key) => key,
                Err(ProtocolError::ProtocolViolation(ref msg))
                    if msg.contains("RSA fingerprints") =>
                {
                    // CDN DC may have rotated its RSA key; refresh help.getCdnConfig once.
                    self.cdn_keys.write().await.remove(&cdn_dc_id);
                    let refreshed = self
                        .ensure_cdn_keys(main_handle, home_dc, cdn_dc_id, true)
                        .await?;
                    generate_auth_key_with_rsa(server_addr, &refreshed, self.reconnect_timeout)
                        .await
                        .map_err(|e| tag_flood_dc(e, cdn_dc_id))?
                }
                Err(e) => return Err(tag_flood_dc(e, cdn_dc_id)),
            };

        self.cdn_auth_keys
            .write()
            .await
            .insert(cdn_dc_id, auth_key.clone());
        Ok(auth_key)
    }

    /// Downloads, decrypts, and SHA-256 verifies a CDN chunk, handling
    /// `cdnFileReuploadNeeded`, missing `FileHash`es, and automatic fallback to
    /// the master DC on hash mismatch or CDN token errors.
    #[expect(
        clippy::too_many_arguments,
        reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
    )]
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

    fn lock_hash_cache(&self) -> std::sync::MutexGuard<'_, CdnHashCache> {
        self.cdn_hash_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn invoke_cdn_with_timeout<R: tl::RemoteCall>(
        &self,
        sender: &mut CdnSender,
        req: &R,
    ) -> Result<R::Return, CdnInvokeFailure> {
        with_timeout(self.reconnect_timeout, sender.invoke(req))
            .await
            .map_err(CdnInvokeFailure::TimedOut)?
            .map_err(CdnInvokeFailure::Invocation)
    }

    async fn return_cdn_sender(&self, pool_key: CdnSenderPoolKey, sender: CdnSender) {
        let mut pool = self.cdn_senders.lock().await;
        let entry = pool.entry(pool_key).or_default();
        if entry.len() < 16 {
            entry.push(sender);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
    )]
    async fn resolve_hash_coverage(
        &self,
        lane_pool: &MediaLanePool,
        redirect: &CdnRedirectInfo,
        master_dc_id: i32,
        token_key: [u8; 32],
        offset: u64,
        req_end: u64,
        hashes: &mut Arc<Vec<FileHashEntry>>,
        queried_hashes: &mut bool,
    ) -> Result<HashCoverage, ProtocolError> {
        let mut coverage = classify_hash_coverage(offset, req_end, hashes);
        if !*queried_hashes && !matches!(coverage, HashCoverage::Complete { .. }) {
            let query_offset = match coverage {
                HashCoverage::Partial { covered_until, .. } => covered_until,
                HashCoverage::Missing | HashCoverage::Complete { .. } => offset,
            };
            let query_offset_i64 = i64::try_from(query_offset).map_err(|_| {
                ProtocolError::InvalidChunkSpec(format!("offset {query_offset} exceeds i64::MAX"))
            })?;
            let fetched = lane_pool
                .invoke_primary_dc(
                    master_dc_id,
                    &tl::functions::upload::GetCdnFileHashes {
                        file_token: redirect.file_token.clone(),
                        offset: query_offset_i64,
                    },
                )
                .await?;
            *queried_hashes = true;
            *hashes = self
                .lock_hash_cache()
                .merge_fetched(token_key, convert_tl_hashes(fetched));
            coverage = classify_hash_coverage(offset, req_end, hashes);
        }
        Ok(coverage)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors CDN sender lookup/creation inputs without a single-use wrapper struct"
    )]
    async fn checkout_cdn_sender(
        &self,
        main_handle: &SenderPoolHandle,
        home_dc: i32,
        dc_id: i32,
        cdn_addr: SocketAddr,
        proxy_url: Option<&str>,
        pool_key: &CdnSenderPoolKey,
        force_fresh: &mut bool,
    ) -> Result<(CdnSender, bool), ProtocolError> {
        let pooled = if *force_fresh {
            *force_fresh = false;
            None
        } else {
            let mut pool = self.cdn_senders.lock().await;
            pool.get_mut(pool_key).and_then(Vec::pop)
        };
        if let Some(s) = pooled {
            return Ok((s, true));
        }

        let auth_key = self
            .get_or_generate_auth_key(main_handle, home_dc, dc_id, cdn_addr, proxy_url)
            .await?;
        let server_addr = make_server_addr(cdn_addr, proxy_url);
        let connect_fut = connect_with_auth(transport::Full::new(), server_addr, *auth_key);
        let sender = with_timeout(self.reconnect_timeout, connect_fut)
            .await
            .map_err(|dur| {
                ProtocolError::TransientDisconnect(format!(
                    "CDN DC {dc_id} connect timed out after {dur:?}"
                ))
            })?
            .map_err(|e| ProtocolError::TransientDisconnect(e.to_string()))?;
        Ok((sender, false))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "fetches subchunks over an active CDN sender with retry/reupload state"
    )]
    async fn fetch_cdn_subchunks(
        &self,
        lane_pool: &MediaLanePool,
        redirect: &CdnRedirectInfo,
        master_dc_id: i32,
        token_key: [u8; 32],
        pool_key: &CdnSenderPoolKey,
        sender: &mut CdnSender,
        initialized: &mut bool,
        subchunks: &[(u64, i32)],
        attempt: usize,
        hashes: &mut Arc<Vec<FileHashEntry>>,
        force_fresh: &mut bool,
    ) -> Result<(Option<Vec<u8>>, bool), ProtocolError> {
        let was_reused = *initialized;
        let single_subchunk = subchunks.len() == 1;
        let mut full_plaintext = Vec::new();

        for &(sub_offset, sub_limit) in subchunks {
            let sub_offset_i64 = i64::try_from(sub_offset).map_err(|_| {
                ProtocolError::InvalidChunkSpec(format!("offset {sub_offset} exceeds i64::MAX"))
            })?;
            let get_cdn_req = tl::functions::upload::GetCdnFile {
                file_token: redirect.file_token.clone(),
                offset: sub_offset_i64,
                limit: sub_limit,
            };
            let invoke_res = if !*initialized {
                let wrapped = tl::functions::InvokeWithLayer {
                    layer: tl::LAYER,
                    query: tl::functions::InitConnection {
                        api_id: self.api_id,
                        device_model: "TDLN".to_string(),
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
                self.invoke_cdn_with_timeout(sender, &wrapped).await
            } else {
                self.invoke_cdn_with_timeout(sender, &get_cdn_req).await
            };

            let cdn_resp = match invoke_res {
                Ok(resp) => {
                    *initialized = true;
                    resp
                }
                Err(CdnInvokeFailure::Invocation(
                    grammers_mtsender::InvocationError::Transport(transport::Error::BadStatus {
                        status: 404,
                    })
                    | grammers_mtsender::InvocationError::Deserialize(
                        mtp::DeserializeError::Transport(transport::Error::BadStatus {
                            status: 404,
                        }),
                    ),
                )) => {
                    self.cdn_senders.lock().await.remove(pool_key);
                    self.cdn_auth_keys.write().await.remove(&redirect.dc_id);
                    *force_fresh = true;
                    if attempt < 2 {
                        return Ok((None, false));
                    }
                    return Err(ProtocolError::TransientDisconnect(
                        "CDN auth key rejected (-404)".to_string(),
                    ));
                }
                Err(err) => {
                    let mapped = match err {
                        CdnInvokeFailure::Invocation(e) => {
                            tag_flood_dc(ProtocolError::from_invocation_error(e), redirect.dc_id)
                        }
                        CdnInvokeFailure::TimedOut(dur) => ProtocolError::TransientDisconnect(
                            format!("CDN DC {} request timed out after {dur:?}", redirect.dc_id),
                        ),
                    };
                    if was_reused
                        && attempt < 2
                        && matches!(mapped, ProtocolError::TransientDisconnect(_))
                    {
                        *force_fresh = true;
                        return Ok((None, false));
                    }
                    return Err(mapped);
                }
            };

            match cdn_resp {
                tl::enums::upload::CdnFile::ReuploadNeeded(needed) => {
                    let reup = lane_pool
                        .invoke_primary_dc(
                            master_dc_id,
                            &tl::functions::upload::ReuploadCdnFile {
                                file_token: redirect.file_token.clone(),
                                request_token: needed.request_token,
                            },
                        )
                        .await?;
                    *hashes = self
                        .lock_hash_cache()
                        .merge_fetched(token_key, convert_tl_hashes(reup));
                    return Ok((None, true));
                }
                tl::enums::upload::CdnFile::File(file) => {
                    if file.bytes.len() > sub_limit as usize {
                        return Err(ProtocolError::ProtocolViolation(format!(
                            "CDN subchunk length {} exceeds requested limit {sub_limit}",
                            file.bytes.len()
                        )));
                    }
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

        Ok((Some(full_plaintext), true))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
    )]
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
            .lock_hash_cache()
            .seed_and_load(token_key, &redirect.file_hashes);
        let mut queried_hashes = false;
        let req_end = offset.checked_add(limit as u64).ok_or_else(|| {
            ProtocolError::InvalidChunkSpec("CDN request end overflow".to_string())
        })?;

        let mut force_fresh = false;
        for attempt in 0..3 {
            let coverage = self
                .resolve_hash_coverage(
                    lane_pool,
                    redirect,
                    master_dc_id,
                    token_key,
                    offset,
                    req_end,
                    &mut hashes,
                    &mut queried_hashes,
                )
                .await?;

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
                HashCoverage::Missing => (offset, req_end, vec![(offset, limit)]),
            };

            let pool_key: CdnSenderPoolKey =
                (redirect.dc_id, cdn_addr, proxy_url.map(str::to_owned));
            let (mut sender, mut initialized) = self
                .checkout_cdn_sender(
                    main_handle,
                    home_dc,
                    redirect.dc_id,
                    cdn_addr,
                    proxy_url,
                    &pool_key,
                    &mut force_fresh,
                )
                .await?;

            let (plaintext_opt, keep_sender) = self
                .fetch_cdn_subchunks(
                    lane_pool,
                    redirect,
                    master_dc_id,
                    token_key,
                    &pool_key,
                    &mut sender,
                    &mut initialized,
                    &subchunks,
                    attempt,
                    &mut hashes,
                    &mut force_fresh,
                )
                .await?;

            if initialized && keep_sender {
                self.return_cdn_sender(pool_key, sender).await;
            }
            let Some(full_plaintext) = plaintext_opt else {
                continue;
            };

            return verify_and_slice_chunk(
                full_plaintext,
                coverage,
                fetch_start,
                fetch_end,
                offset,
                req_end,
                limit,
                &hashes,
            );
        }

        Err(ProtocolError::TransientDisconnect(
            "CDN download exhausted retry attempts".to_string(),
        ))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "verifies and slices a single CDN fetch window into the requested chunk"
)]
fn verify_and_slice_chunk(
    mut full_plaintext: Vec<u8>,
    coverage: HashCoverage,
    fetch_start: u64,
    fetch_end: u64,
    offset: u64,
    req_end: u64,
    limit: i32,
    hashes: &[FileHashEntry],
) -> Result<DownloadChunk, ProtocolError> {
    let max_expected_len = (fetch_end - fetch_start) as usize;
    if full_plaintext.len() > max_expected_len {
        full_plaintext.truncate(max_expected_len);
    }

    verify_cdn_hashes(fetch_start, &full_plaintext, hashes)?;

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
    Ok(DownloadChunk {
        offset,
        bytes: full_plaintext,
        file_type: "cdn".to_string(),
        mtime: 0,
    })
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
    let tl_loc = to_input_file_location(location);
    let req = tl::functions::upload::GetFile {
        precise,
        cdn_supported: false,
        location: tl_loc,
        offset: offset_i64,
        limit,
    };
    let resp = lane_pool.invoke_primary_dc(master_dc_id, &req).await?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cdn_hash_cache_reuses_arc_promotes_lru_and_replaces_overlapping_hashes() {
        let mut cache = CdnHashCache::default();
        let token_key = [0x42u8; 32];
        let seed = vec![FileHashEntry {
            offset: 0,
            limit: 131_072,
            hash: [0x11u8; 32],
        }];
        let loaded = cache.seed_and_load(token_key, &seed);
        assert_eq!(loaded.len(), 1);

        let loaded_again = cache.seed_and_load(token_key, &seed);
        assert!(
            Arc::ptr_eq(&loaded, &loaded_again),
            "hit must be O(1) Arc clone"
        );

        let fetched = vec![FileHashEntry {
            offset: 131_072,
            limit: 131_072,
            hash: [0x22u8; 32],
        }];
        let merged = cache.merge_fetched(token_key, fetched);
        assert_eq!(merged.len(), 2);

        // ReuploadCdnFile returning a refreshed hash for offset 0 must replace the stale hash.
        let new_block0 = vec![0x7au8; 131_072];
        let new_hash0: [u8; 32] = Sha256::digest(&new_block0).into();
        let reuploaded = cache.merge_fetched(
            token_key,
            vec![FileHashEntry {
                offset: 0,
                limit: 131_072,
                hash: new_hash0,
            }],
        );
        assert_eq!(reuploaded.len(), 2);
        assert_eq!(reuploaded[0].hash, new_hash0);
        assert!(verify_cdn_hashes(0, &new_block0, &reuploaded).is_ok());

        // Insert MAX_CACHED_CDN_TOKENS - 1 other keys, touch `token_key` (promoting it to MRU),
        // then insert one more key: the oldest untouched key (`idx == 0`) must be evicted while
        // `token_key` remains cached.
        let mut first_other = [0u8; 32];
        for idx in 0..(MAX_CACHED_CDN_TOKENS - 1) {
            let mut k = [0u8; 32];
            k[0] = (idx as u8).wrapping_add(1);
            k[1] = 0x99;
            if idx == 0 {
                first_other = k;
            }
            let _ = cache.seed_and_load(k, &seed);
        }
        let _ = cache.seed_and_load(token_key, &seed);
        let overflow_key = [0xfe; 32];
        let _ = cache.seed_and_load(overflow_key, &seed);

        assert_eq!(cache.entries.len(), MAX_CACHED_CDN_TOKENS);
        assert!(
            cache.entries.contains_key(&token_key),
            "LRU promotion must retain active token_key"
        );
        assert!(
            !cache.entries.contains_key(&first_other),
            "LRU eviction must drop least-recently-used key"
        );
    }
}
