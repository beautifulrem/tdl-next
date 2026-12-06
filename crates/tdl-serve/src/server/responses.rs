use std::time::{Duration, UNIX_EPOCH};

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Request, Response, StatusCode, header};
use http_body_util::{BodyExt as _, Empty, Full};
use hyper::body::Incoming;

use super::ServeBody;

/// Headers on every response: nothing served here may be cached, and browsers must not
/// sniff a content type other than the one sent.
pub(super) fn insert_base_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
}

pub(super) fn apply_common_media_headers(
    headers: &mut HeaderMap,
    content_type: &http::HeaderValue,
    content_disposition: &http::HeaderValue,
    etag: &str,
    last_modified: Option<&str>,
    content_length: u64,
) {
    headers.insert(
        header::ACCEPT_RANGES,
        http::HeaderValue::from_static("bytes"),
    );
    headers.insert(header::CONTENT_TYPE, content_type.clone());
    headers.insert(header::CONTENT_DISPOSITION, content_disposition.clone());
    insert_base_headers(headers);
    if let Ok(val) = http::HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, val);
    }
    if let Some(lm) = last_modified
        && let Ok(val) = http::HeaderValue::from_str(lm)
    {
        headers.insert(header::LAST_MODIFIED, val);
    }
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(content_length));
}

pub(super) fn unsatisfiable_response(total_size: u64) -> Response<ServeBody> {
    let mut resp = Response::new(empty_body());
    *resp.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
    resp.headers_mut().insert(
        header::ACCEPT_RANGES,
        http::HeaderValue::from_static("bytes"),
    );
    insert_base_headers(resp.headers_mut());
    resp.headers_mut()
        .insert(header::CONTENT_LENGTH, http::HeaderValue::from_static("0"));
    if let Ok(val) = http::HeaderValue::from_str(&format!("bytes */{total_size}")) {
        resp.headers_mut().insert(header::CONTENT_RANGE, val);
    }
    resp
}

pub(super) fn plain_error_response(status: StatusCode, msg: &'static str) -> Response<ServeBody> {
    let body = Full::new(Bytes::from_static(msg.as_bytes()))
        .map_err(|never| match never {})
        .boxed();
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    insert_base_headers(resp.headers_mut());
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        http::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp
}

/// `401 Unauthorized` with the bearer challenge. Its Cache-Control is a plain `no-store`, so
/// no cache, shared or private, keeps an authentication failure.
pub(super) fn unauthorized_response() -> Response<ServeBody> {
    let mut resp = plain_error_response(StatusCode::UNAUTHORIZED, "unauthorized\n");
    resp.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Bearer realm=\"tdln-serve\""),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub(super) fn empty_body() -> ServeBody {
    Empty::<Bytes>::new()
        .map_err(|never| match never {})
        .boxed()
}

/// Parses a canonical `/{dialog_id}/{message_id}` media route, rejecting leading zeros,
/// `-0`, `+`, non-numeric segments, traversal tokens, or non-positive message IDs.
pub(super) fn parse_media_route(path: &str) -> Option<(i64, i32)> {
    let trimmed = path.strip_prefix('/')?;
    if trimmed.contains("..") {
        return None;
    }
    let mut parts = trimmed.split('/');
    let peer_seg = parts.next()?;
    let msg_seg = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if !is_canonical_signed_int(peer_seg) || !is_canonical_positive_int(msg_seg) {
        return None;
    }
    let dialog_id = peer_seg.parse::<i64>().ok()?;
    let message_id = msg_seg.parse::<i32>().ok()?;
    if message_id <= 0 {
        return None;
    }
    Some((dialog_id, message_id))
}

fn is_canonical_signed_int(s: &str) -> bool {
    if s == "0" {
        return true;
    }
    let digits = s.strip_prefix('-').unwrap_or(s);
    is_canonical_positive_int(digits)
}

fn is_canonical_positive_int(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && matches!(bytes[0], b'1'..=b'9')
        && bytes[1..].iter().all(u8::is_ascii_digit)
}

pub(super) fn format_last_modified(secs: i64) -> Option<String> {
    // httpdate accepts Unix timestamps from 1970 through the end of 9999.
    const YEAR_10000_UNIX_SECS: i64 = 253_402_300_800;
    if !(0..YEAR_10000_UNIX_SECS).contains(&secs) {
        return None;
    }
    UNIX_EPOCH
        .checked_add(Duration::from_secs(secs as u64))
        .map(httpdate::fmt_http_date)
}

pub(super) fn if_range_matches(
    if_range: &http::HeaderValue,
    etag: &str,
    last_modified: Option<&str>,
) -> bool {
    let Ok(raw) = if_range.to_str() else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed.starts_with('"') {
        return trimmed == etag;
    }
    if trimmed.starts_with("W/") {
        return false;
    }
    if let Some(lm) = last_modified
        && let (Ok(req_dt), Ok(cur_dt)) = (
            httpdate::parse_http_date(trimmed),
            httpdate::parse_http_date(lm),
        )
    {
        return req_dt == cur_dt;
    }
    false
}

pub(super) fn exceeded_header_budget(req: &Request<Incoming>, max_bytes: usize) -> bool {
    exceeded_header_budget_parts(req.method().as_str(), req.uri(), req.headers(), max_bytes)
}

fn exceeded_header_budget_parts(
    method: &str,
    uri: &http::Uri,
    headers: &HeaderMap,
    max_bytes: usize,
) -> bool {
    let uri_len = uri
        .scheme_str()
        .map_or(0, |s| s.len().saturating_add(3))
        .saturating_add(uri.authority().map_or(0, |a| a.as_str().len()))
        .saturating_add(uri.path_and_query().map_or(0, |pq| pq.as_str().len()));
    let mut total = method.len().saturating_add(uri_len).saturating_add(16);
    if total > max_bytes {
        return true;
    }
    for (name, val) in headers {
        total = total.saturating_add(name.as_str().len() + val.as_bytes().len() + 4);
        if total > max_bytes {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_modified_omits_unrepresentable_timestamps() {
        assert_eq!(format_last_modified(-1), None);
        assert_eq!(format_last_modified(253_402_300_800), None);
        assert_eq!(format_last_modified(i64::MAX), None);
        assert_eq!(
            format_last_modified(0).as_deref(),
            Some("Thu, 01 Jan 1970 00:00:00 GMT")
        );
        assert_eq!(
            format_last_modified(253_402_300_799).as_deref(),
            Some("Fri, 31 Dec 9999 23:59:59 GMT")
        );
    }

    #[test]
    fn route_parser_enforces_canonical_integer_segments() {
        assert_eq!(parse_media_route("/2001/11"), Some((2001, 11)));
        assert_eq!(parse_media_route("/-1002001/11"), Some((-1002001, 11)));
        assert_eq!(parse_media_route("/0/1"), Some((0, 1)));

        for bad in [
            "/002001/11",
            "/2001/0011",
            "/002001/0011",
            "/-0/11",
            "/-002001/11",
            "/00/11",
            "/+2001/11",
            "/2001/+11",
            "/2001/0",
            "/2001/-1",
            "/../2001/11",
            "/2001/11/extra",
            "/2001/11/",
            "//2001/11",
            "/2001//11",
        ] {
            assert_eq!(
                parse_media_route(bad),
                None,
                "expected None for non-canonical route {bad:?}"
            );
        }
    }

    #[test]
    fn header_budget_rejects_oversized_uri_without_headers_and_absolute_authority() {
        let empty = HeaderMap::new();
        let long_path: http::Uri = format!("/{}", "a".repeat(600)).parse().expect("uri");
        assert!(exceeded_header_budget_parts("GET", &long_path, &empty, 512));

        let long_abs: http::Uri = format!("http://{}.example.com/", "b".repeat(520))
            .parse()
            .expect("abs uri");
        assert!(exceeded_header_budget_parts("GET", &long_abs, &empty, 512));

        let small: http::Uri = "/2001/11".parse().expect("small uri");
        assert!(!exceeded_header_budget_parts("GET", &small, &empty, 512));
    }
}
