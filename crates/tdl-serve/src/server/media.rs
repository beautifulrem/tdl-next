use std::sync::Arc;

use bytes::Bytes;
use http::{HeaderMap, Response, StatusCode, header};
use sha2::{Digest as _, Sha256};
use tdl_engine::ServeMediaEntry;
use tdl_protocol::{PayloadId, PeerIdKind, encode_hex_lower};
use tokio::sync::OwnedSemaphorePermit;

use super::ServerState;
use super::responses::{
    apply_common_media_headers, format_last_modified, if_range_matches, precondition_response,
    unsatisfiable_response,
};
use crate::headers::{content_disposition_attachment, sanitize_content_type};
use crate::idle_io::ActiveRequestGuard;
use crate::range::{ByteRange, RangeOutcome, parse_range_header};
use crate::stream::{ServeBody, StreamHold, spawn_range_stream};

struct MediaResponsePlan {
    status: StatusCode,
    content_type: http::HeaderValue,
    content_length: u64,
    content_range: Option<http::HeaderValue>,
    stream_spec: Option<(MultipartParts, Bytes)>,
}

fn plan_media_response(
    state: &ServerState,
    effective_range: Option<&str>,
    content_type: http::HeaderValue,
    total_size: u64,
) -> Option<MediaResponsePlan> {
    let range = match parse_range_header(
        effective_range,
        total_size,
        state.config.limits.max_ranges_per_request,
    ) {
        RangeOutcome::Unsatisfiable => return None,
        RangeOutcome::Multiple(ranges) => {
            return build_multipart_spec(state, &content_type, total_size, ranges);
        }
        RangeOutcome::Full => None,
        RangeOutcome::Single(range) => Some(range),
    };
    let content_range =
        range.map(|r| format!("bytes {}-{}/{total_size}", r.start, r.end_inclusive));
    let bytes = range.or_else(|| {
        total_size.checked_sub(1).map(|end_inclusive| ByteRange {
            start: 0,
            end_inclusive,
        })
    });
    Some(MediaResponsePlan {
        status: if range.is_some() {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        },
        content_type,
        content_length: range.map_or(total_size, ByteRange::len),
        content_range: content_range.and_then(|value| http::HeaderValue::from_str(&value).ok()),
        stream_spec: bytes.map(|r| (vec![(Bytes::new(), r)], Bytes::new())),
    })
}

fn media_etag(entry: &ServeMediaEntry) -> String {
    let mut h = Sha256::new();
    h.update(entry.dialog_id.to_le_bytes());
    h.update(entry.message_id.to_le_bytes());
    h.update(entry.total_size.to_le_bytes());
    match entry.media.location.payload_id() {
        PayloadId::Document(id, thumb_size) => {
            h.update([0]);
            h.update(id.to_le_bytes());
            h.update(thumb_size.as_bytes());
        }
        PayloadId::Photo(id, thumb_size) => {
            h.update([1]);
            h.update(id.to_le_bytes());
            h.update(thumb_size.as_bytes());
        }
        PayloadId::PeerPhoto {
            kind,
            peer_id,
            photo_id,
            big,
        } => {
            let kind = match kind {
                PeerIdKind::User => 0,
                PeerIdKind::Chat => 1,
                PeerIdKind::Channel => 2,
            };
            h.update([2, kind, u8::from(big)]);
            h.update(peer_id.to_le_bytes());
            h.update(photo_id.to_le_bytes());
        }
    }
    format!("\"tdln-{}\"", encode_hex_lower(&h.finalize()))
}

pub(super) fn handle_media_request(
    headers: &HeaderMap,
    entry: ServeMediaEntry,
    is_head: bool,
    state: &Arc<ServerState>,
    in_flight: OwnedSemaphorePermit,
    request_guard: ActiveRequestGuard,
) -> Response<ServeBody> {
    let total_size = entry.total_size;
    let etag = media_etag(&entry);
    let last_modified = entry.mtime.and_then(format_last_modified);
    if let Some(resp) = precondition_response(headers, Some(&etag), last_modified.as_deref()) {
        return resp;
    }
    let content_type = sanitize_content_type(&entry.mime_type);
    let content_disposition = content_disposition_attachment(&entry.file_name);

    // RFC 9110 section 14.2 defines Range for GET only.
    let effective_range = if is_head {
        None
    } else {
        match select_effective_range(headers, &etag) {
            Ok(range) => range,
            Err(()) => return unsatisfiable_response(total_size),
        }
    };
    let Some(plan) = plan_media_response(state, effective_range, content_type, total_size) else {
        return unsatisfiable_response(total_size);
    };

    let mut resp = match plan.stream_spec {
        Some((parts, epilogue)) if !is_head => {
            let reader = state
                .readers
                .get_or_open(&entry, &state.engine, state.takeout_id);
            let hold = StreamHold::new(in_flight, Arc::new(request_guard));
            Response::new(spawn_range_stream(parts, epilogue, reader, state, hold))
        }
        _ => Response::new(ServeBody::Empty),
    };
    *resp.status_mut() = plan.status;
    apply_common_media_headers(
        resp.headers_mut(),
        &plan.content_type,
        &content_disposition,
        &etag,
        last_modified.as_deref(),
        plan.content_length,
    );
    if let Some(cr) = plan.content_range {
        resp.headers_mut().insert(header::CONTENT_RANGE, cr);
    }
    resp
}

fn select_effective_range<'a>(headers: &'a HeaderMap, etag: &str) -> Result<Option<&'a str>, ()> {
    let mut conditions = headers.get_all(header::IF_RANGE).iter();
    if let Some(condition) = conditions.next()
        && (conditions.next().is_some() || !if_range_matches(condition, etag))
    {
        return Ok(None);
    }
    let mut range_headers = headers.get_all(header::RANGE).iter();
    match (range_headers.next(), range_headers.next()) {
        (None, _) => Ok(None),
        (Some(_), Some(_)) => Err(()),
        (Some(v), None) => v.to_str().map(Some).map_err(|_| ()),
    }
}

type MultipartParts = Vec<(Bytes, ByteRange)>;

fn build_multipart_spec(
    state: &ServerState,
    content_type: &http::HeaderValue,
    total_size: u64,
    ranges: Vec<ByteRange>,
) -> Option<MediaResponsePlan> {
    let boundary = state.next_multipart_boundary();
    let part_ct = content_type.to_str().unwrap_or("application/octet-stream");
    let mut parts = Vec::with_capacity(ranges.len());
    let mut total_body_len = 0u64;
    for (idx, range) in ranges.into_iter().enumerate() {
        let lead = if idx == 0 { "" } else { "\r\n" };
        let prefix = format!(
            "{lead}--{boundary}\r\nContent-Type: {part_ct}\r\nContent-Range: bytes {}-{}/{total_size}\r\n\r\n",
            range.start, range.end_inclusive
        );
        total_body_len = total_body_len
            .checked_add(prefix.len() as u64)?
            .checked_add(range.len())?;
        parts.push((Bytes::from(prefix), range));
    }
    let epilogue = Bytes::from(format!("\r\n--{boundary}--\r\n"));
    total_body_len = total_body_len.checked_add(epilogue.len() as u64)?;
    let multipart_ct =
        http::HeaderValue::from_str(&format!("multipart/byteranges; boundary={boundary}"))
            .unwrap_or_else(|_| http::HeaderValue::from_static("multipart/byteranges"));
    Some(MediaResponsePlan {
        status: StatusCode::PARTIAL_CONTENT,
        content_type: multipart_ct,
        content_length: total_body_len,
        content_range: None,
        stream_spec: Some((parts, epilogue)),
    })
}
