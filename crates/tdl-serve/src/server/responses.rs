use std::time::{Duration, UNIX_EPOCH};

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Response, StatusCode, header};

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
    insert_validators(headers, Some(etag), last_modified);
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(content_length));
}

fn insert_validators(headers: &mut HeaderMap, etag: Option<&str>, last_modified: Option<&str>) {
    if let Some(etag) = etag
        && let Ok(val) = HeaderValue::from_str(etag)
    {
        headers.insert(header::ETAG, val);
    }
    if let Some(lm) = last_modified
        && let Ok(val) = http::HeaderValue::from_str(lm)
    {
        headers.insert(header::LAST_MODIFIED, val);
    }
}

/// Compare against the strong ETag of the selected resource. Commas inside
/// a quoted tag are part of its opaque value, even in a list of validators.
fn tag_matches(value: &HeaderValue, etag: Option<&str>, allow_weak: bool) -> bool {
    let mut rest = value.as_bytes().trim_ascii();
    if rest == b"*" {
        return true;
    }
    let Some(etag) = etag else { return false };
    while !rest.is_empty() {
        if let Some(next) = rest.strip_prefix(b",") {
            rest = next.trim_ascii_start();
            continue;
        }
        let weak = rest.strip_prefix(b"W/");
        let tag = weak.unwrap_or(rest);
        let Some(opaque) = tag.strip_prefix(b"\"") else {
            return false;
        };
        let Some(end) = opaque.iter().position(|&byte| byte == b'"') else {
            return false;
        };
        rest = opaque[end + 1..].trim_ascii_start();
        if !rest.is_empty() && !rest.starts_with(b",") {
            return false;
        }
        if (allow_weak || weak.is_none()) && &tag[..end + 2] == etag.as_bytes() {
            return true;
        }
    }
    false
}

fn modified_since(
    headers: &HeaderMap,
    name: header::HeaderName,
    last_modified: Option<&str>,
) -> Option<bool> {
    let mut values = headers.get_all(name).iter();
    let date = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    let since = httpdate::parse_http_date(date).ok()?;
    Some(httpdate::parse_http_date(last_modified?).ok()? > since)
}

/// Evaluate GET and HEAD preconditions after route authorization and before
/// any Range processing, in the order specified by RFC 9110 section 13.2.2.
pub(super) fn precondition_response(
    headers: &HeaderMap,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> Option<Response<ServeBody>> {
    let failed = if headers.contains_key(header::IF_MATCH) {
        !headers
            .get_all(header::IF_MATCH)
            .iter()
            .any(|v| tag_matches(v, etag, false))
    } else {
        modified_since(headers, header::IF_UNMODIFIED_SINCE, last_modified) == Some(true)
    };
    let status = if failed {
        StatusCode::PRECONDITION_FAILED
    } else {
        let unchanged = if headers.contains_key(header::IF_NONE_MATCH) {
            headers
                .get_all(header::IF_NONE_MATCH)
                .iter()
                .any(|v| tag_matches(v, etag, true))
        } else {
            modified_since(headers, header::IF_MODIFIED_SINCE, last_modified) == Some(false)
        };
        if !unchanged {
            return None;
        }
        StatusCode::NOT_MODIFIED
    };
    let mut resp = Response::new(ServeBody::Empty);
    *resp.status_mut() = status;
    insert_base_headers(resp.headers_mut());
    insert_validators(resp.headers_mut(), etag, last_modified);
    Some(resp)
}

pub(super) fn unsatisfiable_response(total_size: u64) -> Response<ServeBody> {
    let mut resp = Response::new(ServeBody::Empty);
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
    let mut resp = Response::new(ServeBody::full(Bytes::from_static(msg.as_bytes())));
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

pub(super) fn if_range_matches(if_range: &http::HeaderValue, etag: &str) -> bool {
    // A Telegram message date survives media edits and is not a strong If-Range validator
    // (RFC 9110 section 13.1.5).
    if_range.to_str().is_ok_and(|raw| raw.trim() == etag)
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
}
