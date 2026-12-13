use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use grammers_mtproto::{mtp, transport};
use grammers_mtsender::{Sender, ServerAddr, connect_with_auth};
use grammers_tl_types as tl;
use sha2::{Digest as _, Sha256};
use tokio::sync::RwLock;
use zeroize::Zeroizing;

use super::dh_rsa::{RsaPublicKeyEntry, generate_auth_key_with_rsa};
use super::verify::{
    CdnHashCache, HashCoverage, classify_hash_coverage, decrypt_cdn_chunk_in_place,
    plan_cdn_fetch_subchunks, verify_cdn_hashes,
};
use crate::chunk::validate_download_chunk;
use crate::error::ProtocolError;
use crate::fileref::to_input_file_location;
use crate::grammers_backend::{MainHandle, invoke_dc_with_timeout, tag_flood_dc};
use crate::lanes::MediaLanePool;
use crate::takeout::wrap_with_takeout;
use crate::timeout::with_timeout;
use crate::types::{CdnRedirectInfo, DownloadChunk, FileHashEntry, FileLocation, TakeoutSessionId};

type CdnSenderPoolKey = (i32, SocketAddr);
type CdnSender = Sender<transport::Full, mtp::Encrypted>;

#[derive(Clone)]
struct CachedCdnAuthKey {
    generation: u64,
    key: Zeroizing<[u8; 256]>,
}

struct PooledCdnSender {
    generation: u64,
    sender: CdnSender,
}

struct CdnSenderPool {
    proxy_url: Option<Zeroizing<String>>,
    epoch: u64,
    senders: HashMap<CdnSenderPoolKey, Vec<PooledCdnSender>>,
}

struct CheckedOutSender<'a> {
    client: &'a CdnClient,
    pool_key: CdnSenderPoolKey,
    sender: Option<CdnSender>,
    key_gen: u64,
    pool_epoch: u64,
    initialized: bool,
    recycle: bool,
}

impl CheckedOutSender<'_> {
    fn sender_mut(&mut self) -> &mut CdnSender {
        self.sender.as_mut().expect("checked-out sender missing")
    }
}

impl Drop for CheckedOutSender<'_> {
    fn drop(&mut self) {
        if self.recycle
            && let Some(sender) = self.sender.take()
        {
            self.client.return_cdn_sender_sync(
                self.pool_key,
                self.key_gen,
                self.pool_epoch,
                sender,
            );
        }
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
    cdn_auth_keys: RwLock<HashMap<i32, CachedCdnAuthKey>>,
    next_auth_key_gen: AtomicU64,
    cdn_init_locks: crate::dc_locks::DcLocks,
    cdn_senders: std::sync::Mutex<CdnSenderPool>,
    shut_down: AtomicBool,
    cdn_hash_cache: std::sync::Mutex<CdnHashCache>,
}

impl CdnClient {
    pub(crate) fn new(
        api_id: i32,
        test_cdn_key: Option<Arc<RsaPublicKeyEntry>>,
        reconnect_timeout: Option<Duration>,
        proxy_url: Option<Zeroizing<String>>,
    ) -> Self {
        Self {
            api_id,
            test_cdn_key,
            reconnect_timeout,
            cdn_keys: RwLock::new(HashMap::new()),
            cdn_auth_keys: RwLock::new(HashMap::new()),
            next_auth_key_gen: AtomicU64::new(1),
            cdn_init_locks: crate::dc_locks::DcLocks::new(),
            cdn_senders: std::sync::Mutex::new(CdnSenderPool {
                proxy_url,
                epoch: 0,
                senders: HashMap::new(),
            }),
            shut_down: AtomicBool::new(false),
            cdn_hash_cache: std::sync::Mutex::new(CdnHashCache::default()),
        }
    }

    fn ensure_open(&self) -> Result<(), ProtocolError> {
        if self.shut_down.load(Ordering::Acquire) {
            return Err(ProtocolError::TransientDisconnect(
                "backend shut down".to_string(),
            ));
        }
        Ok(())
    }

    fn lock_senders(&self) -> std::sync::MutexGuard<'_, CdnSenderPool> {
        self.cdn_senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn set_proxy_url(&self, proxy_url: Option<Zeroizing<String>>) {
        let mut pool = self.lock_senders();
        pool.proxy_url = proxy_url;
        pool.epoch = pool.epoch.wrapping_add(1);
        pool.senders.clear();
    }

    pub(crate) fn shutdown(&self) {
        self.shut_down.store(true, Ordering::Release);
        let mut pool = self.lock_senders();
        pool.epoch = pool.epoch.wrapping_add(1);
        pool.senders.clear();
    }

    async fn ensure_cdn_keys(
        &self,
        main_handle: &MainHandle,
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
        guard.extend(map);
        guard.get(&cdn_dc_id).cloned().ok_or_else(|| {
            ProtocolError::ProtocolViolation(format!("no CDN RSA public keys for DC {cdn_dc_id}"))
        })
    }

    async fn store_auth_key(&self, dc_id: i32, key: Zeroizing<[u8; 256]>) -> CachedCdnAuthKey {
        let generation = self.next_auth_key_gen.fetch_add(1, Ordering::Relaxed);
        let entry = CachedCdnAuthKey { generation, key };
        self.cdn_auth_keys
            .write()
            .await
            .insert(dc_id, entry.clone());
        entry
    }

    async fn invalidate_cdn_auth_key(&self, dc_id: i32, failed_gen: u64) {
        // Hold `cdn_auth_keys` write lock across sender eviction so `return_cdn_sender_sync`
        // (which holds the read lock) cannot re-insert a stale-generation sender.
        let mut keys = self.cdn_auth_keys.write().await;
        if keys
            .get(&dc_id)
            .is_some_and(|entry| entry.generation == failed_gen)
        {
            keys.remove(&dc_id);
        }
        let mut pool = self.lock_senders();
        pool.senders.retain(|&(key_dc_id, _), senders| {
            if key_dc_id == dc_id {
                senders.retain(|s| s.generation != failed_gen);
            }
            !senders.is_empty()
        });
    }

    async fn get_or_generate_auth_key(
        &self,
        main_handle: &MainHandle,
        home_dc: i32,
        cdn_dc_id: i32,
        cdn_addr: SocketAddr,
        proxy_url: Option<&str>,
    ) -> Result<CachedCdnAuthKey, ProtocolError> {
        self.ensure_open()?;
        if let Some(key) = self.cdn_auth_keys.read().await.get(&cdn_dc_id).cloned() {
            return Ok(key);
        }

        let _guard = self.cdn_init_locks.lock(cdn_dc_id).await;
        self.ensure_open()?;
        if let Some(key) = self.cdn_auth_keys.read().await.get(&cdn_dc_id).cloned() {
            return Ok(key);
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

        Ok(self.store_auth_key(cdn_dc_id, auth_key).await)
    }

    /// Downloads, decrypts, and SHA-256 verifies a CDN chunk, handling
    /// `cdnFileReuploadNeeded`, missing `FileHash`es, and automatic fallback to
    /// the master DC on hash mismatch or CDN token errors.
    #[expect(
        clippy::too_many_arguments,
        reason = "single protocol entry point constructing the internal CdnFetchCtx"
    )]
    pub(crate) async fn fetch_cdn_chunk_with_fallback(
        &self,
        main_handle: &MainHandle,
        lane_pool: &MediaLanePool,
        home_dc: i32,
        redirect: &CdnRedirectInfo,
        master_dc_id: i32,
        cdn_addr: Option<SocketAddr>,
        offset: u64,
        limit: i32,
        precise: bool,
    ) -> Result<DownloadChunk, ProtocolError> {
        self.ensure_open()?;
        validate_download_chunk(offset, limit, precise)?;
        let Some(cdn_addr) = cdn_addr else {
            let Some(ref loc) = redirect.location else {
                return Err(ProtocolError::NotFound(format!(
                    "no CDN endpoint for DC {}",
                    redirect.dc_id
                )));
            };
            tracing::warn!(
                dc_id = redirect.dc_id,
                master_dc_id,
                offset,
                "no CDN endpoint for redirected DC; falling back to master DC"
            );
            return fetch_from_master_dc(
                lane_pool,
                master_dc_id,
                loc,
                offset,
                limit,
                precise,
                redirect.takeout_id,
            )
            .await;
        };
        let ctx = CdnFetchCtx {
            client: self,
            main_handle,
            lane_pool,
            home_dc,
            redirect,
            master_dc_id,
            cdn_addr,
            token_key: Sha256::digest(&redirect.file_token).into(),
            pool_key: (redirect.dc_id, cdn_addr),
        };

        match (ctx.try_fetch(offset, limit).await, &redirect.location) {
            (Ok(chunk), _) => Ok(chunk),
            (
                Err(
                    err @ (ProtocolError::CdnHashMismatch { .. }
                    | ProtocolError::ProtocolViolation(_)),
                ),
                Some(loc),
            ) => {
                tracing::warn!(
                    dc_id = redirect.dc_id,
                    master_dc_id,
                    offset,
                    error = %err,
                    "CDN verification/token failed; falling back to master DC"
                );
                fetch_from_master_dc(
                    lane_pool,
                    master_dc_id,
                    loc,
                    offset,
                    limit,
                    precise,
                    redirect.takeout_id,
                )
                .await
            }
            (Err(err), _) => Err(err),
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

    fn return_cdn_sender_sync(
        &self,
        pool_key: CdnSenderPoolKey,
        generation: u64,
        pool_epoch: u64,
        sender: CdnSender,
    ) {
        let Ok(keys) = self.cdn_auth_keys.try_read() else {
            return;
        };
        if keys
            .get(&pool_key.0)
            .is_none_or(|entry| entry.generation != generation)
        {
            return;
        }
        let mut pool = self.lock_senders();
        if self.shut_down.load(Ordering::Acquire) || pool.epoch != pool_epoch {
            return;
        }
        let entry = pool.senders.entry(pool_key).or_default();
        if entry.len() < 16 {
            entry.push(PooledCdnSender { generation, sender });
        }
    }
}

struct CdnFetchCtx<'a> {
    client: &'a CdnClient,
    main_handle: &'a MainHandle,
    lane_pool: &'a MediaLanePool,
    home_dc: i32,
    redirect: &'a CdnRedirectInfo,
    master_dc_id: i32,
    cdn_addr: SocketAddr,
    token_key: [u8; 32],
    pool_key: CdnSenderPoolKey,
}

impl CdnFetchCtx<'_> {
    async fn resolve_hash_coverage(
        &self,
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
            let fetched = self
                .lane_pool
                .invoke_primary_dc(
                    self.master_dc_id,
                    &tl::functions::upload::GetCdnFileHashes {
                        file_token: self.redirect.file_token.clone(),
                        offset: query_offset_i64,
                    },
                )
                .await?;
            *queried_hashes = true;
            *hashes = self
                .client
                .lock_hash_cache()
                .merge_fetched(self.token_key, convert_tl_hashes(fetched));
            coverage = classify_hash_coverage(offset, req_end, hashes);
        }
        Ok(coverage)
    }

    async fn checkout_sender(
        &self,
        force_fresh: &mut bool,
    ) -> Result<CheckedOutSender<'_>, ProtocolError> {
        let (pooled, pool_epoch, proxy_url) = {
            let mut pool = self.client.lock_senders();
            self.client.ensure_open()?;
            let epoch = pool.epoch;
            let proxy_url = pool.proxy_url.clone();
            let sender = if *force_fresh {
                *force_fresh = false;
                None
            } else {
                pool.senders.get_mut(&self.pool_key).and_then(Vec::pop)
            };
            (sender, epoch, proxy_url)
        };
        if let Some(pooled) = pooled {
            return Ok(CheckedOutSender {
                client: self.client,
                pool_key: self.pool_key,
                sender: Some(pooled.sender),
                key_gen: pooled.generation,
                pool_epoch,
                initialized: true,
                recycle: true,
            });
        }

        let dc_id = self.redirect.dc_id;
        let proxy_str = proxy_url.as_deref().map(String::as_str);
        let cached_key = self
            .client
            .get_or_generate_auth_key(
                self.main_handle,
                self.home_dc,
                dc_id,
                self.cdn_addr,
                proxy_str,
            )
            .await?;
        self.client.ensure_open()?;
        let server_addr = make_server_addr(self.cdn_addr, proxy_str);
        let connect_fut = connect_with_auth(transport::Full::new(), server_addr, *cached_key.key);
        let sender = with_timeout(self.client.reconnect_timeout, connect_fut)
            .await
            .map_err(|dur| {
                ProtocolError::TransientDisconnect(format!(
                    "CDN DC {dc_id} connect timed out after {dur:?}"
                ))
            })?
            .map_err(|e| ProtocolError::TransientDisconnect(e.to_string()))?;
        Ok(CheckedOutSender {
            client: self.client,
            pool_key: self.pool_key,
            sender: Some(sender),
            key_gen: cached_key.generation,
            pool_epoch,
            initialized: false,
            recycle: false,
        })
    }

    async fn invoke_get_cdn_file(
        &self,
        sender: &mut CdnSender,
        initialized: bool,
        sub_offset: u64,
        sub_limit: i32,
    ) -> Result<Result<tl::enums::upload::CdnFile, CdnInvokeFailure>, ProtocolError> {
        crate::cooldown::wait_for_dc(self.redirect.dc_id).await;
        let sub_offset_i64 = i64::try_from(sub_offset).map_err(|_| {
            ProtocolError::InvalidChunkSpec(format!("offset {sub_offset} exceeds i64::MAX"))
        })?;
        let req = tl::functions::upload::GetCdnFile {
            file_token: self.redirect.file_token.clone(),
            offset: sub_offset_i64,
            limit: sub_limit,
        };
        if !initialized {
            let wrapped = tl::functions::InvokeWithLayer {
                layer: tl::LAYER,
                query: tl::functions::InitConnection {
                    api_id: self.client.api_id,
                    device_model: "TDLN".to_string(),
                    system_version: "1.0".to_string(),
                    app_version: env!("CARGO_PKG_VERSION").to_string(),
                    system_lang_code: "en".to_string(),
                    lang_pack: String::new(),
                    lang_code: "en".to_string(),
                    proxy: None,
                    params: None,
                    query: req,
                },
            };
            Ok(self.client.invoke_cdn_with_timeout(sender, &wrapped).await)
        } else {
            Ok(self.client.invoke_cdn_with_timeout(sender, &req).await)
        }
    }

    fn map_invoke_failure(&self, err: CdnInvokeFailure) -> ProtocolError {
        match err {
            CdnInvokeFailure::Invocation(e) => {
                tag_flood_dc(ProtocolError::from_invocation_error(e), self.redirect.dc_id)
            }
            CdnInvokeFailure::TimedOut(dur) => ProtocolError::TransientDisconnect(format!(
                "CDN DC {} request timed out after {dur:?}",
                self.redirect.dc_id
            )),
        }
    }

    async fn fetch_subchunks(
        &self,
        checked_out: &mut CheckedOutSender<'_>,
        subchunks: &[(u64, i32)],
        attempt: usize,
        hashes: &mut Arc<Vec<FileHashEntry>>,
        force_fresh: &mut bool,
    ) -> Result<(Option<Vec<u8>>, bool), ProtocolError> {
        let was_reused = checked_out.initialized;
        let single_subchunk = subchunks.len() == 1;
        let mut full_plaintext = Vec::new();

        for &(sub_offset, sub_limit) in subchunks {
            checked_out.recycle = false;
            let initialized = checked_out.initialized;
            let cdn_resp = match self
                .invoke_get_cdn_file(checked_out.sender_mut(), initialized, sub_offset, sub_limit)
                .await?
            {
                Ok(resp) => {
                    checked_out.initialized = true;
                    checked_out.recycle = true;
                    resp
                }
                Err(err) if is_cdn_404(&err) => {
                    self.client
                        .invalidate_cdn_auth_key(self.redirect.dc_id, checked_out.key_gen)
                        .await;
                    *force_fresh = true;
                    if attempt < 2 {
                        return Ok((None, false));
                    }
                    return Err(ProtocolError::TransientDisconnect(
                        "CDN auth key rejected (-404)".to_string(),
                    ));
                }
                Err(err) => {
                    let mapped = self.map_invoke_failure(err);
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
                    let reup = self
                        .lane_pool
                        .invoke_primary_dc(
                            self.master_dc_id,
                            &tl::functions::upload::ReuploadCdnFile {
                                file_token: self.redirect.file_token.clone(),
                                request_token: needed.request_token,
                            },
                        )
                        .await?;
                    *hashes = self
                        .client
                        .lock_hash_cache()
                        .merge_fetched(self.token_key, convert_tl_hashes(reup));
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
                        &self.redirect.encryption_key,
                        &self.redirect.encryption_iv,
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

    async fn try_fetch(&self, offset: u64, limit: i32) -> Result<DownloadChunk, ProtocolError> {
        let mut hashes = self
            .client
            .lock_hash_cache()
            .seed_and_load(self.token_key, &self.redirect.file_hashes);
        let mut queried_hashes = false;
        let req_end = offset.checked_add(limit as u64).ok_or_else(|| {
            ProtocolError::InvalidChunkSpec("CDN request end overflow".to_string())
        })?;

        let mut force_fresh = false;
        for attempt in 0..3 {
            let coverage = self
                .resolve_hash_coverage(offset, req_end, &mut hashes, &mut queried_hashes)
                .await?;
            let (fetch_start, fetch_end, subchunks) = match coverage {
                HashCoverage::Complete {
                    fetch_start,
                    fetch_end,
                }
                | HashCoverage::Partial {
                    fetch_start,
                    covered_until: fetch_end,
                } => (
                    fetch_start,
                    fetch_end,
                    plan_cdn_fetch_subchunks(fetch_start, fetch_end)?,
                ),
                HashCoverage::Missing => {
                    let fetch_start = offset - (offset % 4096);
                    let subchunks = plan_cdn_fetch_subchunks(fetch_start, req_end)?;
                    (fetch_start, req_end, subchunks)
                }
            };

            let mut checked_out = self.checkout_sender(&mut force_fresh).await?;
            let (plaintext_opt, _keep_sender) = self
                .fetch_subchunks(
                    &mut checked_out,
                    &subchunks,
                    attempt,
                    &mut hashes,
                    &mut force_fresh,
                )
                .await?;
            drop(checked_out);

            if let Some(full_plaintext) = plaintext_opt {
                return verify_and_slice_chunk(
                    full_plaintext,
                    coverage,
                    (fetch_start, fetch_end),
                    (offset, req_end),
                    limit,
                    &hashes,
                );
            }
        }

        Err(ProtocolError::TransientDisconnect(
            "CDN download exhausted retry attempts".to_string(),
        ))
    }
}

fn is_cdn_404(err: &CdnInvokeFailure) -> bool {
    matches!(err, CdnInvokeFailure::Invocation(e) if crate::error::is_transport_404(e))
}

fn verify_and_slice_chunk(
    mut full_plaintext: Vec<u8>,
    coverage: HashCoverage,
    (fetch_start, fetch_end): (u64, u64),
    (offset, req_end): (u64, u64),
    limit: i32,
    hashes: &[FileHashEntry],
) -> Result<DownloadChunk, ProtocolError> {
    if matches!(coverage, HashCoverage::Missing) {
        return Err(ProtocolError::CdnHashMismatch {
            offset,
            limit: limit as usize,
        });
    }

    // Partial coverage is authoritative EOF: the master DC supplied no continuation hash.
    // The requested limit may exceed the remaining file bytes, so a verified short chunk is valid.

    let max_expected_len = (fetch_end - fetch_start) as usize;
    if full_plaintext.len() > max_expected_len {
        full_plaintext.truncate(max_expected_len);
    }

    verify_cdn_hashes(fetch_start, &full_plaintext, hashes)?;

    if full_plaintext.len() < max_expected_len {
        return Err(ProtocolError::CdnHashMismatch {
            offset: fetch_start + full_plaintext.len() as u64,
            limit: max_expected_len - full_plaintext.len(),
        });
    }

    let rel_start = (offset - fetch_start) as usize;
    let rel_end = ((req_end - fetch_start) as usize).min(full_plaintext.len());
    full_plaintext.truncate(rel_end);
    if rel_start > 0 {
        full_plaintext.drain(..rel_start);
    }
    Ok(DownloadChunk {
        offset,
        bytes: full_plaintext,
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
    takeout_id: Option<TakeoutSessionId>,
) -> Result<DownloadChunk, ProtocolError> {
    let offset_i64 = i64::try_from(offset).map_err(|_| {
        ProtocolError::InvalidChunkSpec(format!("offset {offset} exceeds i64::MAX"))
    })?;
    let req = tl::functions::upload::GetFile {
        precise,
        cdn_supported: false,
        location: to_input_file_location(location),
        offset: offset_i64,
        limit,
    };
    let response = match takeout_id {
        Some(id) => {
            lane_pool
                .invoke_primary_dc(master_dc_id, &wrap_with_takeout(id, req))
                .await?
        }
        None => lane_pool.invoke_primary_dc(master_dc_id, &req).await?,
    };
    match response {
        tl::enums::upload::File::File(f) => Ok(DownloadChunk {
            offset,
            bytes: f.bytes,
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

    async fn dummy_sender(addr: SocketAddr, key_byte: u8) -> CdnSender {
        connect_with_auth(
            transport::Full::new(),
            ServerAddr::Tcp { address: addr },
            [key_byte; 256],
        )
        .await
        .expect("connect dummy sender to local listener")
    }

    #[tokio::test]
    async fn invalidate_cdn_auth_key_preserves_newer_generation() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");
        let accept_task = tokio::spawn(async move {
            let mut conns = Vec::new();
            for _ in 0..4 {
                if let Ok((stream, _)) = listener.accept().await {
                    conns.push(stream);
                }
            }
            conns
        });

        let client = CdnClient::new(12345, None, Some(Duration::from_secs(5)), None);
        let dc_id = 203;
        let pool_key: CdnSenderPoolKey = (dc_id, addr);
        let epoch0 = client.lock_senders().epoch;

        let gen1 = client
            .store_auth_key(dc_id, Zeroizing::new([1u8; 256]))
            .await;
        let sender_gen1_a = dummy_sender(addr, 1).await;
        let sender_gen1_b = dummy_sender(addr, 1).await;
        client.return_cdn_sender_sync(pool_key, gen1.generation, epoch0, sender_gen1_a);

        // A concurrent worker refreshes the DC auth key to gen2 and pools a gen2 sender.
        let gen2 = client
            .store_auth_key(dc_id, Zeroizing::new([2u8; 256]))
            .await;
        assert_ne!(gen1.generation, gen2.generation);
        let sender_gen2 = dummy_sender(addr, 2).await;
        client.return_cdn_sender_sync(pool_key, gen2.generation, epoch0, sender_gen2);

        // Late -404 from an in-flight gen1 request must NOT wipe gen2's key or sender.
        client.invalidate_cdn_auth_key(dc_id, gen1.generation).await;

        {
            let keys = client.cdn_auth_keys.read().await;
            let cached = keys.get(&dc_id).expect("gen2 key must survive gen1 -404");
            assert_eq!(cached.generation, gen2.generation);
            assert_eq!(cached.key[0], 2);
        }
        {
            let pool = client.lock_senders();
            let senders = pool
                .senders
                .get(&pool_key)
                .expect("gen2 sender must survive gen1 -404");
            assert_eq!(senders.len(), 1);
            assert_eq!(senders[0].generation, gen2.generation);
        }

        // Returning another in-flight gen1 sender after rotation must be ignored.
        client.return_cdn_sender_sync(pool_key, gen1.generation, epoch0, sender_gen1_b);
        assert_eq!(
            client.lock_senders().senders.get(&pool_key).map(Vec::len),
            Some(1)
        );

        // set_proxy_url atomically updates proxy_url, clears senders, and bumps epoch so
        // in-flight senders from an older epoch are dropped.
        let next_proxy = Some(Zeroizing::new("socks5://127.0.0.1:1080".to_string()));
        client.set_proxy_url(next_proxy.clone());
        {
            let pool = client.lock_senders();
            assert!(!pool.senders.contains_key(&pool_key));
            assert_eq!(pool.proxy_url, next_proxy);
            assert_eq!(pool.epoch, epoch0 + 1);
        }
        let stale_epoch_sender = dummy_sender(addr, 2).await;
        client.return_cdn_sender_sync(pool_key, gen2.generation, epoch0, stale_epoch_sender);
        assert!(
            !client.lock_senders().senders.contains_key(&pool_key),
            "stale-epoch sender must not be re-pooled after set_proxy_url"
        );

        // Invalidating the current generation removes both the key and its pooled sender.
        client.invalidate_cdn_auth_key(dc_id, gen2.generation).await;
        assert!(!client.cdn_auth_keys.read().await.contains_key(&dc_id));
        assert!(!client.lock_senders().senders.contains_key(&pool_key));

        // Shutdown rejects subsequent CDN fetches without dialing.
        client.shutdown();
        assert!(client.ensure_open().is_err());

        let _conns = accept_task.await.expect("accept task");
    }

    #[tokio::test]
    async fn checked_out_sender_drop_recycles_only_after_success() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");
        let accept_task = tokio::spawn(async move {
            let mut conns = Vec::new();
            for _ in 0..2 {
                if let Ok((stream, _)) = listener.accept().await {
                    conns.push(stream);
                }
            }
            conns
        });

        let client = CdnClient::new(12345, None, Some(Duration::from_secs(5)), None);
        let dc_id = 204;
        let pool_key: CdnSenderPoolKey = (dc_id, addr);
        let epoch = client.lock_senders().epoch;
        let auth = client
            .store_auth_key(dc_id, Zeroizing::new([7u8; 256]))
            .await;

        let recycled = dummy_sender(addr, 7).await;
        drop(CheckedOutSender {
            client: &client,
            pool_key,
            sender: Some(recycled),
            key_gen: auth.generation,
            pool_epoch: epoch,
            initialized: true,
            recycle: true,
        });
        assert_eq!(
            client.lock_senders().senders.get(&pool_key).map(Vec::len),
            Some(1)
        );

        let discarded = dummy_sender(addr, 7).await;
        drop(CheckedOutSender {
            client: &client,
            pool_key,
            sender: Some(discarded),
            key_gen: auth.generation,
            pool_epoch: epoch,
            initialized: true,
            recycle: false,
        });
        assert_eq!(
            client.lock_senders().senders.get(&pool_key).map(Vec::len),
            Some(1)
        );

        let _conns = accept_task.await.expect("accept task");
    }

    #[test]
    fn verify_and_slice_chunk_rejects_missing_hash_coverage() {
        let prefix = vec![0xABu8; 1024];
        let prefix_hash: [u8; 32] = Sha256::digest(&prefix).into();

        // Scenario A: precise=true at non-4KiB offset 1024 aligns fetch_start down to 0.
        // A rogue CDN returning only [0..1024) matches the earlier hash and must NOT be
        // accepted as an unverified empty EOF.
        let hashes_a = vec![FileHashEntry {
            offset: 0,
            limit: 1024,
            hash: prefix_hash,
        }];
        let err_a = verify_and_slice_chunk(
            prefix,
            HashCoverage::Missing,
            (0, 2048),
            (1024, 2048),
            1024,
            &hashes_a,
        )
        .expect_err("Missing coverage must fail closed instead of returning empty EOF");
        assert!(matches!(
            err_a,
            ProtocolError::CdnHashMismatch {
                offset: 1024,
                limit: 1024
            }
        ));

        // Scenario B: gapped hashes where CDN returns only the covered prefix must fail closed.
        let block = vec![0xCDu8; 131_072];
        let block_hash: [u8; 32] = Sha256::digest(&block).into();
        let hashes_b = vec![
            FileHashEntry {
                offset: 0,
                limit: 131_072,
                hash: block_hash,
            },
            FileHashEntry {
                offset: 262_144,
                limit: 131_072,
                hash: block_hash,
            },
        ];
        let err_b = verify_and_slice_chunk(
            block.clone(),
            HashCoverage::Missing,
            (0, 524_288),
            (0, 524_288),
            524_288,
            &hashes_b,
        )
        .expect_err("Missing coverage across hash gap must fail closed on short read");
        assert!(matches!(
            err_b,
            ProtocolError::CdnHashMismatch {
                offset: 0,
                limit: 524_288
            }
        ));
        assert!(matches!(
            err_b,
            ProtocolError::CdnHashMismatch {
                offset: 0,
                limit: 524_288
            }
        ));
    }

    #[test]
    fn verify_and_slice_chunk_accepts_verified_partial_eof() {
        let block = vec![0xCDu8; 131_072];
        let block_hash: [u8; 32] = Sha256::digest(&block).into();
        let hashes = vec![FileHashEntry {
            offset: 0,
            limit: 131_072,
            hash: block_hash,
        }];
        let chunk = verify_and_slice_chunk(
            block.clone(),
            HashCoverage::Partial {
                fetch_start: 0,
                covered_until: 131_072,
            },
            (0, 131_072),
            (0, 524_288),
            524_288,
            &hashes,
        )
        .expect("authoritative final hash block is a legitimate short EOF chunk");
        assert_eq!(chunk.offset, 0);
        assert_eq!(chunk.bytes, block);
    }
}
