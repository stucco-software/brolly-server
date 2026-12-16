//! A binary sent from an open file (stage 4d, P1, Reads): 64 KiB chunks,
//! an explicit `Content-Length`, and a single byte range.
//!
//! `pub` items in a `pub mod`: `RangeRule::Always` has no caller until
//! `getBlob`, and a never-built `pub(crate)` variant is `dead_code`.

use std::io::{Seek, SeekFrom};

use axum::body::{Body, Bytes};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::io::AsyncReadExt;

const CHUNK: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ranged {
    Full,
    Partial { start: u64, end: u64 },
    Unsatisfiable,
}

/// When a `Range` is honoured: on the Solid surface only with no `If-Range`
/// or an `If-Range` equal to the strong `ETag` the 200 would carry; on
/// `getBlob` always (a CID's bytes never change).
#[derive(Debug, Clone, Copy)]
pub enum RangeRule<'a> {
    IfRange(&'a str),
    Always,
}

/// A position: one or more ASCII digits. RFC 9110 puts no bound on its
/// length, so one too long for a `u64` saturates rather than making the
/// range malformed: `bytes=99999999999999999999-` is unsatisfiable (416)
/// and `bytes=0-99999999999999999999` is the whole file, as the RFC reads.
fn digits(s: &str) -> Option<u64> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().unwrap_or(u64::MAX))
}

/// RFC 9110 §14.2, one range only. Anything else is ignored (`Full`). The
/// unit is case-insensitive (§14.1).
pub fn parse_range(value: &str, len: u64) -> Ranged {
    let Some((unit, spec)) = value.trim().split_once('=') else {
        return Ranged::Full;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return Ranged::Full;
    }
    if spec.contains(',') {
        return Ranged::Full;
    }
    let Some((first, last)) = spec.trim().split_once('-') else {
        return Ranged::Full;
    };
    let (first, last) = (first.trim(), last.trim());
    if first.is_empty() {
        let Some(suffix) = digits(last) else {
            return Ranged::Full;
        };
        if suffix == 0 || len == 0 {
            return Ranged::Unsatisfiable;
        }
        return Ranged::Partial {
            start: len.saturating_sub(suffix),
            end: len - 1,
        };
    }
    let Some(start) = digits(first) else {
        return Ranged::Full;
    };
    let end = match last {
        "" => u64::MAX,
        last => match digits(last) {
            Some(end) if end >= start => end,
            _ => return Ranged::Full,
        },
    };
    if start >= len {
        return Ranged::Unsatisfiable;
    }
    Ranged::Partial {
        start,
        end: end.min(len - 1),
    }
}

/// `len` bytes from `file`'s position, in chunks of at most 64 KiB, never
/// collected.
fn body(file: std::fs::File, len: u64) -> Body {
    let file = tokio::fs::File::from_std(file);
    Body::from_stream(futures_util::stream::unfold(
        Some((file, len)),
        |state| async move {
            let (mut file, remaining) = state?;
            if remaining == 0 {
                return None;
            }
            let mut buf = vec![0; usize::try_from(remaining.min(CHUNK)).unwrap_or(0)];
            match file.read(&mut buf).await {
                // A file shorter than recorded: end, and let the client see
                // a short read against `Content-Length`.
                Ok(0) => None,
                Ok(n) => {
                    buf.truncate(n);
                    let read = u64::try_from(n).unwrap_or(remaining);
                    Some((
                        Ok::<_, std::io::Error>(Bytes::from(buf)),
                        Some((file, remaining.saturating_sub(read))),
                    ))
                }
                Err(e) => Some((Err(e), None)),
            }
        },
    ))
}

/// The answer for a binary: 200, 206 or 416, with `Content-Type`,
/// `Content-Length` and `Accept-Ranges`. The caller adds its own headers.
pub fn send_file(
    mut file: std::fs::File,
    len: u64,
    range: Option<&str>,
    if_range: Option<&str>,
    rule: RangeRule<'_>,
    content_type: &str,
) -> Response {
    let honoured = match rule {
        RangeRule::Always => true,
        // A strong comparison (§13.1.5): a weak tag, a date, or any other
        // tag gets the full 200.
        RangeRule::IfRange(etag) => if_range
            .map(str::trim)
            .is_none_or(|tag| !tag.starts_with("W/") && tag == etag),
    };
    let ranged = match range {
        Some(value) if honoured => parse_range(value, len),
        _ => Ranged::Full,
    };
    let (status, start, count) = match ranged {
        Ranged::Full => (StatusCode::OK, 0, len),
        Ranged::Partial { start, end } => (StatusCode::PARTIAL_CONTENT, start, end - start + 1),
        Ranged::Unsatisfiable => {
            let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            if let Ok(value) = HeaderValue::from_str(&format!("bytes */{len}")) {
                response.headers_mut().insert(header::CONTENT_RANGE, value);
            }
            return response;
        }
    };
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let mut response = (status, body(file, count)).into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(content_type) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(count));
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if status == StatusCode::PARTIAL_CONTENT
        && let Ok(value) =
            HeaderValue::from_str(&format!("bytes {start}-{}/{len}", start + count - 1))
    {
        headers.insert(header::CONTENT_RANGE, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(start: u64, end: u64) -> Ranged {
        Ranged::Partial { start, end }
    }

    #[test]
    fn a_closed_range() {
        assert_eq!(parse_range("bytes=10-19", 100), p(10, 19));
    }

    #[test]
    fn the_first_byte_alone() {
        assert_eq!(parse_range("bytes=0-0", 100), p(0, 0));
    }

    #[test]
    fn the_last_byte_alone() {
        assert_eq!(parse_range("bytes=-1", 100), p(99, 99));
    }

    #[test]
    fn an_open_range() {
        assert_eq!(parse_range("bytes=90-", 100), p(90, 99));
    }

    #[test]
    fn a_suffix_range() {
        assert_eq!(parse_range("bytes=-5", 100), p(95, 99));
    }

    #[test]
    fn a_suffix_longer_than_the_file_is_the_whole_file() {
        assert_eq!(parse_range("bytes=-500", 100), p(0, 99));
    }

    #[test]
    fn an_end_past_the_file_is_clamped() {
        assert_eq!(parse_range("bytes=5-999", 10), p(5, 9));
    }

    #[test]
    fn a_start_past_the_end_is_unsatisfiable() {
        assert_eq!(parse_range("bytes=20-30", 10), Ranged::Unsatisfiable);
        assert_eq!(parse_range("bytes=10-", 10), Ranged::Unsatisfiable);
    }

    #[test]
    fn any_range_of_an_empty_file_is_unsatisfiable() {
        assert_eq!(parse_range("bytes=0-", 0), Ranged::Unsatisfiable);
        assert_eq!(parse_range("bytes=0-0", 0), Ranged::Unsatisfiable);
        assert_eq!(parse_range("bytes=-1", 0), Ranged::Unsatisfiable);
    }

    #[test]
    fn a_zero_suffix_is_unsatisfiable() {
        assert_eq!(parse_range("bytes=-0", 10), Ranged::Unsatisfiable);
    }

    #[test]
    fn an_overflowing_position_saturates() {
        assert_eq!(parse_range("bytes=0-99999999999999999999", 10), p(0, 9));
        assert_eq!(
            parse_range("bytes=99999999999999999999-", 10),
            Ranged::Unsatisfiable
        );
        assert_eq!(parse_range("bytes=-99999999999999999999", 10), p(0, 9));
    }

    #[test]
    fn the_unit_is_case_insensitive() {
        assert_eq!(parse_range("Bytes=0-1", 10), p(0, 1));
    }

    #[test]
    fn two_ranges_are_ignored() {
        assert_eq!(parse_range("bytes=0-1,3-4", 10), Ranged::Full);
    }

    #[test]
    fn garbage_is_ignored() {
        for value in [
            "bytes=x-",
            "items=0-1",
            "bytes=5-2",
            "bytes=+1-2",
            "bytes=-",
            "bytes=1",
        ] {
            assert_eq!(parse_range(value, 10), Ranged::Full, "{value}");
        }
    }

    fn a_file(bytes: &[u8]) -> (tempfile::NamedTempFile, std::fs::File) {
        use std::io::Write as _;
        let mut temp = tempfile::NamedTempFile::new().unwrap();
        temp.write_all(bytes).unwrap();
        let file = std::fs::File::open(temp.path()).unwrap();
        (temp, file)
    }

    #[test]
    fn if_range_must_be_the_strong_etag() {
        let bytes = [0u8; 20];
        let etag = "\"v1.bin\"";
        let status = |if_range: Option<&str>, rule: RangeRule<'_>| {
            let (_temp, file) = a_file(&bytes);
            send_file(file, 20, Some("bytes=0-4"), if_range, rule, "image/png").status()
        };
        assert_eq!(
            status(Some(etag), RangeRule::IfRange(etag)),
            StatusCode::PARTIAL_CONTENT
        );
        assert_eq!(
            status(None, RangeRule::IfRange(etag)),
            StatusCode::PARTIAL_CONTENT
        );
        assert_eq!(
            status(Some("W/\"v1.bin\""), RangeRule::IfRange(etag)),
            StatusCode::OK
        );
        assert_eq!(
            status(
                Some("Wed, 21 Oct 2015 07:28:00 GMT"),
                RangeRule::IfRange(etag)
            ),
            StatusCode::OK
        );
        assert_eq!(
            status(Some("\"v0.bin\""), RangeRule::IfRange(etag)),
            StatusCode::OK
        );
        assert_eq!(
            status(Some("\"v0.bin\""), RangeRule::Always),
            StatusCode::PARTIAL_CONTENT
        );
    }

    #[tokio::test]
    async fn a_partial_answer_carries_its_range_and_only_its_bytes() {
        let bytes: Vec<u8> = (0..100u8).collect();
        let (_temp, file) = a_file(&bytes);
        let response = send_file(
            file,
            100,
            Some("bytes=10-19"),
            None,
            RangeRule::Always,
            "image/png",
        );
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        let headers = response.headers();
        assert_eq!(headers[header::CONTENT_LENGTH], "10");
        assert_eq!(headers[header::CONTENT_RANGE], "bytes 10-19/100");
        assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], &bytes[10..20]);
    }

    #[test]
    fn an_unsatisfiable_range_is_416_with_the_length() {
        let (_temp, file) = a_file(&[1u8; 10]);
        let response = send_file(
            file,
            10,
            Some("bytes=10-"),
            None,
            RangeRule::Always,
            "image/png",
        );
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes */10");
    }
}
