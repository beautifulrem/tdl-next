use std::collections::HashMap;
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
    CdnHashCache, HashCoverage, classify_hash_coverage, decrypt_cdn_chunk_in_place,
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
        guard.extend(map);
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
        if let Some(key) = self.cdn_auth_keys.read().await.get(&cdn_dc_id).cloned() {
            return Ok(key);
        }

        let _guard = self.cdn_init_locks.lock(cdn_dc_id).await;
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
        reason = "single protocol entry point constructing the internal CdnFetchCtx"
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
        let ctx = CdnFetchCtx {
            client: self,
            main_handle,
            lane_pool,
            home_dc,
            redirect,
            master_dc_id,
            cdn_addr,
            proxy_url,
            token_key: Sha256::digest(&redirect.file_token).into(),
            pool_key: (redirect.dc_id, cdn_addr, proxy_url.map(str::to_owned)),
        };

        match ctx.try_fetch(offset, limit).await {
            Ok(chunk) => Ok(chunk),
            Err(
                err @ (ProtocolError::CdnHashMismatch { .. } | ProtocolError::ProtocolViolation(_)),
            ) if redirect.location.is_some() => {
                let Some(ref loc) = redirect.location else {
                    return Err(err);
                };
                tracing::warn!(
                    dc_id = redirect.dc_id,
                    master_dc_id,
                    offset,
                    error = %err,
                    "CDN verification/token failed; falling back to master DC"
                );
                fetch_from_master_dc(lane_pool, master_dc_id, loc, offset, limit, precise).await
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
}

struct CdnFetchCtx<'a> {
    client: &'a CdnClient,
    main_handle: &'a SenderPoolHandle,
    lane_pool: &'a MediaLanePool,
    home_dc: i32,
    redirect: &'a CdnRedirectInfo,
    master_dc_id: i32,
    cdn_addr: SocketAddr,
    proxy_url: Option<&'a str>,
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
    ) -> Result<(CdnSender, bool), ProtocolError> {
        let pooled = if *force_fresh {
            *force_fresh = false;
            None
        } else {
            self.client
                .cdn_senders
                .lock()
                .await
                .get_mut(&self.pool_key)
                .and_then(Vec::pop)
        };
        if let Some(s) = pooled {
            return Ok((s, true));
        }

        let dc_id = self.redirect.dc_id;
        let auth_key = self
            .client
            .get_or_generate_auth_key(
                self.main_handle,
                self.home_dc,
                dc_id,
                self.cdn_addr,
                self.proxy_url,
            )
            .await?;
        let server_addr = make_server_addr(self.cdn_addr, self.proxy_url);
        let connect_fut = connect_with_auth(transport::Full::new(), server_addr, *auth_key);
        let sender = with_timeout(self.client.reconnect_timeout, connect_fut)
            .await
            .map_err(|dur| {
                ProtocolError::TransientDisconnect(format!(
                    "CDN DC {dc_id} connect timed out after {dur:?}"
                ))
            })?
            .map_err(|e| ProtocolError::TransientDisconnect(e.to_string()))?;
        Ok((sender, false))
    }

    async fn invoke_get_cdn_file(
        &self,
        sender: &mut CdnSender,
        initialized: bool,
        sub_offset: u64,
        sub_limit: i32,
    ) -> Result<Result<tl::enums::upload::CdnFile, CdnInvokeFailure>, ProtocolError> {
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

    async fn fetch_subchunks(
        &self,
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
            let cdn_resp = match self
                .invoke_get_cdn_file(sender, *initialized, sub_offset, sub_limit)
                .await?
            {
                Ok(resp) => {
                    *initialized = true;
                    resp
                }
                Err(err) if is_cdn_404(&err) => {
                    self.client.cdn_senders.lock().await.remove(&self.pool_key);
                    self.client
                        .cdn_auth_keys
                        .write()
                        .await
                        .remove(&self.redirect.dc_id);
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
                        CdnInvokeFailure::Invocation(e) => tag_flood_dc(
                            ProtocolError::from_invocation_error(e),
                            self.redirect.dc_id,
                        ),
                        CdnInvokeFailure::TimedOut(dur) => {
                            ProtocolError::TransientDisconnect(format!(
                                "CDN DC {} request timed out after {dur:?}",
                                self.redirect.dc_id
                            ))
                        }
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

            let (mut sender, mut initialized) = self.checkout_sender(&mut force_fresh).await?;
            let (plaintext_opt, keep_sender) = self
                .fetch_subchunks(
                    &mut sender,
                    &mut initialized,
                    &subchunks,
                    attempt,
                    &mut hashes,
                    &mut force_fresh,
                )
                .await?;

            if initialized && keep_sender {
                self.client
                    .return_cdn_sender(self.pool_key.clone(), sender)
                    .await;
            }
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
    matches!(
        err,
        CdnInvokeFailure::Invocation(
            grammers_mtsender::InvocationError::Transport(transport::Error::BadStatus {
                status: 404,
            }) | grammers_mtsender::InvocationError::Deserialize(mtp::DeserializeError::Transport(
                transport::Error::BadStatus { status: 404 }
            ),),
        )
    )
}

fn verify_and_slice_chunk(
    mut full_plaintext: Vec<u8>,
    coverage: HashCoverage,
    (fetch_start, fetch_end): (u64, u64),
    (offset, req_end): (u64, u64),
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
    let req = tl::functions::upload::GetFile {
        precise,
        cdn_supported: false,
        location: to_input_file_location(location),
        offset: offset_i64,
        limit,
    };
    match lane_pool.invoke_primary_dc(master_dc_id, &req).await? {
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
