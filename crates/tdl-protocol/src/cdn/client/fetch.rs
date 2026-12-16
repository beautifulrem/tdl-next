use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use grammers_mtproto::transport;
use grammers_mtsender::connect_with_auth;
use grammers_tl_types as tl;
use sha2::{Digest as _, Sha256};

use super::{CdnClient, CdnSender, CheckedOutSender, convert_tl_hashes, make_server_addr};
use crate::cdn::verify::{
    HashCoverage, classify_hash_coverage, decrypt_cdn_chunk_in_place, plan_cdn_fetch_subchunks,
    verify_cdn_hashes,
};
use crate::chunk::ChunkSpec;
use crate::error::ProtocolError;
use crate::grammers_backend::{MainHandle, tag_flood_dc};
use crate::lanes::MediaLanePool;
use crate::takeout::wrap_with_takeout;
use crate::timeout::with_timeout;
use crate::types::{CdnRedirectInfo, DownloadChunk, FileHashEntry, FileLocation, TakeoutSessionId};

enum CdnInvokeFailure {
    Invocation(grammers_mtsender::InvocationError),
    TimedOut(Duration),
}

impl CdnClient {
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
        spec: ChunkSpec,
    ) -> Result<DownloadChunk, ProtocolError> {
        self.ensure_open()?;
        let offset = spec.offset;
        let location = if let Some(cdn_addr) = cdn_addr {
            let ctx = CdnFetchCtx {
                client: self,
                main_handle,
                lane_pool,
                home_dc,
                redirect,
                master_dc_id,
                cdn_addr,
                token_key: Sha256::digest(&redirect.file_token).into(),
            };
            match ctx.try_fetch(offset, spec.limit).await {
                Ok(chunk) => return Ok(chunk),
                Err(
                    err @ (ProtocolError::CdnHashMismatch { .. }
                    | ProtocolError::ProtocolViolation(_)),
                ) => {
                    let Some(loc) = &redirect.location else {
                        return Err(err);
                    };
                    tracing::warn!(
                        dc_id = redirect.dc_id,
                        master_dc_id,
                        offset,
                        error = %err,
                        "CDN verification/token failed; falling back to master DC"
                    );
                    loc
                }
                Err(err) => return Err(err),
            }
        } else {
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
            loc
        };
        fetch_from_master_dc(lane_pool, master_dc_id, location, spec, redirect.takeout_id).await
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
        force_fresh: bool,
    ) -> Result<CheckedOutSender<'_>, ProtocolError> {
        let pool_key = (self.redirect.dc_id, self.cdn_addr);
        let (pooled, pool_epoch, proxy_url) = {
            let mut pool = self.client.lock_senders();
            self.client.ensure_open()?;
            let epoch = pool.epoch;
            let proxy_url = pool.proxy_url.clone();
            let sender = if force_fresh {
                None
            } else {
                pool.senders.get_mut(&pool_key).and_then(Vec::pop)
            };
            (sender, epoch, proxy_url)
        };
        if let Some(pooled) = pooled {
            return Ok(CheckedOutSender {
                client: self.client,
                pool_key,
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
            pool_key,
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
    ) -> Result<Option<Vec<u8>>, ProtocolError> {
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
                Err(CdnInvokeFailure::Invocation(e)) if crate::error::is_transport_404(&e) => {
                    self.client
                        .invalidate_cdn_auth_key(self.redirect.dc_id, checked_out.key_gen)
                        .await;

                    if attempt < 2 {
                        return Ok(None);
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
                        return Ok(None);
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
                    return Ok(None);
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

        Ok(Some(full_plaintext))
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
            let mut checked_out = self.checkout_sender(force_fresh).await?;
            let plaintext = self
                .fetch_subchunks(&mut checked_out, &subchunks, attempt, &mut hashes)
                .await?;
            // Reupload requests can reuse a healthy connection. Rejections
            // and interrupted requests must retry on a new connection.
            force_fresh = !checked_out.recycle;
            drop(checked_out);

            if let Some(full_plaintext) = plaintext {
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

pub(super) fn verify_and_slice_chunk(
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
    spec: ChunkSpec,
    takeout_id: Option<TakeoutSessionId>,
) -> Result<DownloadChunk, ProtocolError> {
    let req = spec.get_file_request(location, false)?;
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
            offset: spec.offset,
            bytes: f.bytes,
            mtime: f.mtime,
        }),
        tl::enums::upload::File::CdnRedirect(r) => Err(ProtocolError::ProtocolViolation(format!(
            "master DC returned unexpected nested CDN redirect to DC {}",
            r.dc_id
        ))),
    }
}
