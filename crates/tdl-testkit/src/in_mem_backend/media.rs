use super::{InMemBackend, fill_deterministic};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tdl_protocol::{
    CdnRedirectInfo, DownloadChunk, FileLocation, LaneLease, MediaPool, MediaPoolMetrics,
    ProtocolError, TakeoutSessionId, async_trait, validate_download_chunk, validate_upload_request,
};

#[async_trait]
impl MediaPool for InMemBackend {
    async fn acquire_lane(&self, dc_id: i32) -> Result<LaneLease, ProtocolError> {
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks.on_acquire_lane(dc_id).await
        {
            return res;
        }
        let tag = self.lane_seq.fetch_add(1, Ordering::Relaxed);
        let lane_idx = if self.default_lanes > 0 {
            (tag as usize) % self.default_lanes
        } else {
            0
        };
        Ok(LaneLease::new(
            dc_id,
            lane_idx,
            self.default_lanes > 0,
            tag,
            Arc::clone(&self.in_flight),
        ))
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
        // Same gate as `GrammersBackend::get_file_chunk`, so a planner bug fails here too.
        validate_download_chunk(offset, limit, precise)?;
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks
                .on_get_file_chunk(
                    lease,
                    location,
                    offset,
                    limit,
                    precise,
                    cdn_supported,
                    takeout_id,
                )
                .await
        {
            return res;
        }

        let n = self.get_file_calls.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(delay) = self.faults.chunk_delay {
            tokio::time::sleep(delay).await;
        }
        if self.faults.stall_every_n > 0
            && n.is_multiple_of(self.faults.stall_every_n)
            && let Some(stall) = self.faults.stall_delay
        {
            tokio::time::sleep(stall).await;
        }

        let file_id = match location {
            FileLocation::Document { id, .. } | FileLocation::Photo { id, .. } => *id,
            FileLocation::PeerPhoto { photo_id, .. } => *photo_id,
        };
        if let Some(fail_id) = self.faults.fail_file_id
            && file_id == fail_id
            && offset == self.faults.fail_offset
        {
            return Err(ProtocolError::ProtocolViolation("RPC_500_INTERNAL".into()));
        }

        let file_size = self
            .file_sizes
            .get(&file_id)
            .copied()
            .unwrap_or(self.default_file_size);
        let max_len = limit.max(0) as u64;
        let bytes = if offset >= file_size {
            Vec::new()
        } else {
            let take = max_len.min(file_size - offset) as usize;
            if let Some(ref shared) = self.payload_override {
                let start = usize::try_from(offset).unwrap_or(usize::MAX);
                if start >= shared.len() {
                    Vec::new()
                } else {
                    let end = start.saturating_add(take).min(shared.len());
                    shared[start..end].to_vec()
                }
            } else {
                let mut out = vec![0u8; take];
                fill_deterministic(&mut out, offset);
                out
            }
        };

        Ok(DownloadChunk {
            offset,
            bytes,
            mtime: 1_700_000_000,
        })
    }

    async fn get_cdn_file_chunk(
        &self,
        redirect: &CdnRedirectInfo,
        master_dc_id: i32,
        offset: u64,
        limit: i32,
        precise: bool,
    ) -> Result<DownloadChunk, ProtocolError> {
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks
                .on_get_cdn_file_chunk(redirect, master_dc_id, offset, limit, precise)
                .await
        {
            return res;
        }
        Err(ProtocolError::ProtocolViolation(
            "cdn not configured in in-memory mock".into(),
        ))
    }

    async fn save_file_part(
        &self,
        lease: &LaneLease,
        file_id: i64,
        part_index: i32,
        bytes: Vec<u8>,
    ) -> Result<(), ProtocolError> {
        validate_upload_request(part_index, None, bytes.len())?;
        if let Some(hooks) = &self.hooks
            && let Some(res) = hooks
                .on_save_file_part(lease, file_id, part_index, &bytes)
                .await
        {
            return res;
        }
        self.record_upload(bytes.len());
        Ok(())
    }

    async fn save_big_file_part(
        &self,
        _lease: &LaneLease,
        _file_id: i64,
        part_index: i32,
        total_parts: i32,
        bytes: Vec<u8>,
    ) -> Result<(), ProtocolError> {
        validate_upload_request(part_index, Some(total_parts), bytes.len())?;
        self.record_upload(bytes.len());
        Ok(())
    }

    async fn pool_metrics(&self) -> MediaPoolMetrics {
        if self.default_lanes == 0 {
            return MediaPoolMetrics::default();
        }
        MediaPoolMetrics {
            total_lanes: self.default_lanes,
            total_in_flight: self.in_flight.load(Ordering::Acquire),
            lanes_per_dc: HashMap::from([(self.home_dc, self.default_lanes)]),
            media_only_dcs: self.media_only_dcs.clone(),
        }
    }
}

impl InMemBackend {
    fn record_upload(&self, len: usize) {
        self.uploaded_parts.fetch_add(1, Ordering::AcqRel);
        self.uploaded_bytes.fetch_add(len as u64, Ordering::AcqRel);
    }
}
