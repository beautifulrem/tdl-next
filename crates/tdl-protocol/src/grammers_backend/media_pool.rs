use std::sync::atomic::Ordering;

use async_trait::async_trait;
use grammers_tl_types as tl;

use super::{GrammersBackend, tag_flood_dc};
use crate::cdn::convert_tl_hashes;
use crate::chunk::{validate_download_chunk, validate_upload_part};
use crate::error::ProtocolError;
use crate::fileref::to_input_file_location;
use crate::takeout::wrap_with_takeout;
use crate::traits::MediaPool;
use crate::types::{
    CdnRedirectInfo, DownloadChunk, FileLocation, LaneLease, MediaPoolMetrics, TakeoutSessionId,
};

impl GrammersBackend {
    fn needs_config_refresh_for_lane(&self, dc_id: i32, home_dc: i32) -> bool {
        let refreshed = self.is_config_refreshed();
        if self.test_dc_key.is_some() && !refreshed {
            return true;
        }
        if dc_id == home_dc {
            return false;
        }
        if !self.session.has_dc_endpoint(dc_id, self.config.use_ipv6) {
            return true;
        }
        self.config.prefer_media_only
            && !refreshed
            && !self
                .session
                .dc_endpoint_table()
                .preferred_media_addr(dc_id, self.config.use_ipv6)
                .is_some_and(|(_, is_media)| is_media)
    }
}

#[async_trait]
impl MediaPool for GrammersBackend {
    async fn acquire_lane(&self, dc_id: i32) -> Result<LaneLease, ProtocolError> {
        let home_dc = self.session.home_dc_id();
        self.refresh_dc_config_if(|| self.needs_config_refresh_for_lane(dc_id, home_dc))
            .await
            .map_err(|e| tag_flood_dc(e, home_dc))?;
        self.lane_pool.acquire_lane(dc_id).await
    }

    async fn get_file_chunk(
        &self,
        lease: &LaneLease,
        location: &FileLocation,
        offset: u64,
        limit: i32,
        precise: bool,
        cdn_supported: bool,
        takeout_id: Option<TakeoutSessionId>,
    ) -> Result<DownloadChunk, ProtocolError> {
        validate_download_chunk(offset, limit, precise)?;
        let offset_i64 = i64::try_from(offset).map_err(|_| {
            ProtocolError::InvalidChunkSpec(format!("offset {offset} exceeds i64::MAX"))
        })?;
        let tl_loc = to_input_file_location(location);
        let req = tl::functions::upload::GetFile {
            precise,
            cdn_supported,
            location: tl_loc,
            offset: offset_i64,
            limit,
        };

        let resp = match takeout_id {
            Some(tid) => {
                self.lane_pool
                    .invoke_on_lease(lease, &wrap_with_takeout(tid, req))
                    .await?
            }
            None => self.lane_pool.invoke_on_lease(lease, &req).await?,
        };

        match resp {
            tl::enums::upload::File::File(f) => Ok(DownloadChunk {
                offset,
                bytes: f.bytes,
                mtime: f.mtime,
            }),
            tl::enums::upload::File::CdnRedirect(r) => {
                let key: [u8; 32] = r.encryption_key.try_into().map_err(|_| {
                    ProtocolError::ProtocolViolation(
                        "invalid CDN encryption_key length".to_string(),
                    )
                })?;
                let iv: [u8; 16] = r.encryption_iv.try_into().map_err(|_| {
                    ProtocolError::ProtocolViolation("invalid CDN encryption_iv length".to_string())
                })?;
                Err(ProtocolError::CdnRedirect(Box::new(CdnRedirectInfo {
                    dc_id: r.dc_id,
                    file_token: r.file_token,
                    encryption_key: key,
                    encryption_iv: iv,
                    file_hashes: convert_tl_hashes(r.file_hashes),
                    location: Some(location.clone()),
                })))
            }
        }
    }

    async fn get_cdn_file_chunk(
        &self,
        redirect: &CdnRedirectInfo,
        master_dc_id: i32,
        offset: u64,
        limit: i32,
        precise: bool,
    ) -> Result<DownloadChunk, ProtocolError> {
        let home_dc = self.session.home_dc_id();
        self.ensure_home_ready()
            .await
            .map_err(|e| tag_flood_dc(e, home_dc))?;
        let needs_refresh = || {
            let cdn_missing = self
                .session
                .dc_endpoint_table()
                .cdn_addr(redirect.dc_id, self.config.use_ipv6)
                .is_none()
                && !self
                    .missing_cdn_dcs
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .contains(&redirect.dc_id);
            (self.test_dc_key.is_some() && !self.is_config_refreshed())
                || (!self
                    .session
                    .has_dc_endpoint(master_dc_id, self.config.use_ipv6)
                    && master_dc_id != home_dc)
                || cdn_missing
        };
        let seen_epoch = self.config_refresh_epoch.load(Ordering::Acquire);
        let cdn_addr = if needs_refresh() {
            let _guard = self.config_refresh_lock.lock().await;
            if self.config_refresh_epoch.load(Ordering::Acquire) == seen_epoch && needs_refresh() {
                self.refresh_dc_config_locked()
                    .await
                    .map_err(|e| tag_flood_dc(e, home_dc))?;
            }
            let addr = self
                .session
                .dc_endpoint_table()
                .cdn_addr(redirect.dc_id, self.config.use_ipv6);
            if addr.is_none() {
                self.missing_cdn_dcs
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(redirect.dc_id);
            }
            addr
        } else {
            self.session
                .dc_endpoint_table()
                .cdn_addr(redirect.dc_id, self.config.use_ipv6)
        };
        self.cdn_client
            .fetch_cdn_chunk_with_fallback(
                &self.main,
                &self.lane_pool,
                home_dc,
                redirect,
                master_dc_id,
                cdn_addr,
                offset,
                limit,
                precise,
            )
            .await
    }

    async fn save_file_part(
        &self,
        lease: &LaneLease,
        file_id: i64,
        part_index: i32,
        bytes: Vec<u8>,
    ) -> Result<(), ProtocolError> {
        if part_index < 0 {
            return Err(ProtocolError::InvalidChunkSpec(format!(
                "upload part_index must be non-negative, got {part_index}"
            )));
        }
        let part_len = i32::try_from(bytes.len()).map_err(|_| {
            ProtocolError::InvalidChunkSpec("upload part size exceeds i32::MAX".to_string())
        })?;
        validate_upload_part(part_len, true)?;
        let req = tl::functions::upload::SaveFilePart {
            file_id,
            file_part: part_index,
            bytes,
        };
        let ok: bool = self.lane_pool.invoke_on_lease(lease, &req).await?;
        if !ok {
            return Err(ProtocolError::ProtocolViolation(
                "upload.saveFilePart returned false".to_string(),
            ));
        }
        Ok(())
    }

    async fn save_big_file_part(
        &self,
        lease: &LaneLease,
        file_id: i64,
        part_index: i32,
        total_parts: i32,
        bytes: Vec<u8>,
    ) -> Result<(), ProtocolError> {
        if part_index < 0 || total_parts <= 0 || part_index >= total_parts {
            return Err(ProtocolError::InvalidChunkSpec(format!(
                "invalid big upload part indices: part_index={part_index}, total_parts={total_parts}"
            )));
        }
        let part_len = i32::try_from(bytes.len()).map_err(|_| {
            ProtocolError::InvalidChunkSpec("upload part size exceeds i32::MAX".to_string())
        })?;
        let is_last = part_index + 1 == total_parts;
        validate_upload_part(part_len, is_last)?;
        let req = tl::functions::upload::SaveBigFilePart {
            file_id,
            file_part: part_index,
            file_total_parts: total_parts,
            bytes,
        };
        let ok: bool = self.lane_pool.invoke_on_lease(lease, &req).await?;
        if !ok {
            return Err(ProtocolError::ProtocolViolation(
                "upload.saveBigFilePart returned false".to_string(),
            ));
        }
        Ok(())
    }

    async fn pool_metrics(&self) -> MediaPoolMetrics {
        self.lane_pool.metrics().await
    }
}
