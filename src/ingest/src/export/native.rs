//! The pure parts of the Data export's two ways around a refused S3 request
//! (docs/plans/data-export.md, "When S3 refuses a file"): the existence check by a one-byte
//! `GET` range, and B2's own (native) API, which the copy falls back to when the S3 path
//! answers a 403. The Data Worker (`src/data-worker/src/export/native.rs`) does the I/O.

use serde_json::{Value, json};

use crate::audit::{FailureCategory, FailureReason};

/// The code of a verify that found no object where B2 had just accepted one.
pub const ABSENT_CODE: &str = "absent_after_put";

/// Whether `url` is a B2 address the native API may send to: `https://` on a host under
/// `backblazeb2.com` (the API) or `backblaze.com` (upload pods), with no port or user.
pub fn b2_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or_default();
    !host.is_empty()
        && host
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'.'))
        && (host.ends_with(".backblazeb2.com") || host.ends_with(".backblaze.com"))
}

/// The total size in a `Content-Range` answer: `bytes 0-0/<total>` for a part, or
/// `bytes */<total>` for an unsatisfiable range. `None` when the total is unknown (`*`) or the
/// header is not one.
pub fn content_range_total(header: &str) -> Option<u64> {
    let rest = header.trim().strip_prefix("bytes")?;
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    let (range, total) = rest.trim_start().split_once('/')?;
    let range_ok = range == "*"
        || range.split_once('-').is_some_and(|(a, b)| {
            !a.is_empty()
                && !b.is_empty()
                && a.bytes().all(|c| c.is_ascii_digit())
                && b.bytes().all(|c| c.is_ascii_digit())
        });
    if !range_ok || total.is_empty() || !total.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    total.parse().ok()
}

/// An object's size from the answer to a `GET` with `Range: bytes=0-0`: a 206's
/// `Content-Range` total, or a 200's (the whole object, as an empty one may answer)
/// `Content-Length`. `None` for any other answer, or one without the header it needs.
pub fn ranged_size(
    status: u16,
    content_range: Option<&str>,
    content_length: Option<u64>,
) -> Option<u64> {
    match status {
        206 => content_range.and_then(content_range_total),
        200 => content_range
            .and_then(content_range_total)
            .or(content_length),
        _ => None,
    }
}

/// A file name as B2's native API takes it in `X-Bz-File-Name` (and a value in an
/// `X-Bz-Info-*` header): its UTF-8 bytes, every one percent-encoded but the unreserved
/// characters (`A-Z a-z 0-9 - . _ ~`) and `/`. A space is `%20`, never `+`.
pub fn encode(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The redacted reason of a native API error, whose body is JSON `{status, code, message}`:
/// the HTTP status and the cleaned `code`, never the `message` (it can name the file). 408,
/// 429, 5xx and `service_unavailable` are [`FailureCategory::B2Unavailable`]; any other is
/// [`FailureCategory::B2Refused`].
pub fn native_failure(status: u16, body: &str) -> FailureReason {
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let status = if (100..=599).contains(&status) {
        Some(status)
    } else {
        parsed["status"]
            .as_u64()
            .and_then(|s| u16::try_from(s).ok())
            .filter(|s| (100..=599).contains(s))
    };
    let code = parsed["code"].as_str().and_then(FailureReason::clean_code);
    let unavailable = status.is_some_and(|s| s == 408 || s == 429 || s >= 500)
        || code.as_deref() == Some("service_unavailable");
    FailureReason {
        category: if unavailable {
            FailureCategory::B2Unavailable
        } else {
            FailureCategory::B2Refused
        },
        status,
        code,
    }
}

/// The `message` of a native API error body, on one line. Like an S3 `<Message>` it can name
/// the file: see [`crate::backup_upload::error_message`].
pub fn native_message(body: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    let message = parsed["message"]
        .as_str()?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!message.is_empty()).then_some(message)
}

/// A verify that found no object where B2 had just accepted one.
pub fn absent_after_put() -> FailureReason {
    FailureReason {
        category: FailureCategory::B2Refused,
        status: None,
        code: Some(ABSENT_CODE.into()),
    }
}

/// The S3 refusal that sends a check (before or after the put) to the native API besides a
/// 403: B2 answered round 3's range `GET`s of 25,037 files with it, at every kind of name.
pub const CHECK_FALLBACK_CODES: &[&str] = &["InvalidRequest"];

/// Whether a failed S3 request at `stage` sends the file to the native API: a refusal with a
/// 403, with or without a code, at any stage; a 400 with a code in [`CHECK_FALLBACK_CODES`]
/// at the check before the put or the verify after it; or a verify that found nothing after
/// B2 accepted the put. Anything else (unavailable, a different existing object, no
/// retention, a changed source, a refused put) stays the S3 path's failure.
pub fn falls_back(stage: &str, reason: &FailureReason) -> bool {
    use crate::export::stage;
    if reason.category != FailureCategory::B2Refused {
        return false;
    }
    let check_400 = reason.status == Some(400)
        && matches!(stage, stage::CHECK | stage::VERIFY)
        && reason
            .code
            .as_deref()
            .is_some_and(|c| CHECK_FALLBACK_CODES.contains(&c));
    reason.status == Some(403) || check_400 || reason.code.as_deref() == Some(ABSENT_CODE)
}

/// The bucket's ID from a `b2_authorize_account` answer, when the key is restricted to it
/// (`apiInfo.storageApi.allowed.buckets`, or the older `allowed.bucketId`).
pub fn authorized_bucket_id(auth: &Value, bucket: &str) -> Option<String> {
    let allowed = &auth["apiInfo"]["storageApi"]["allowed"];
    if let Some(buckets) = allowed["buckets"].as_array() {
        return buckets
            .iter()
            .find(|b| b["name"].as_str() == Some(bucket))
            .and_then(|b| b["id"].as_str())
            .map(str::to_string);
    }
    (allowed["bucketName"].as_str() == Some(bucket))
        .then(|| allowed["bucketId"].as_str().map(str::to_string))
        .flatten()
}

/// The bucket's ID from a `b2_list_buckets` answer.
pub fn listed_bucket_id(listed: &Value, bucket: &str) -> Option<String> {
    listed["buckets"]
        .as_array()?
        .iter()
        .find(|b| b["bucketName"].as_str() == Some(bucket))
        .and_then(|b| b["bucketId"].as_str())
        .map(str::to_string)
}

/// The file named exactly `name` in a `b2_list_file_names` answer (asked from `name`, one
/// file), if it is an uploaded file.
pub fn listed_file<'a>(listed: &'a Value, name: &str) -> Option<&'a Value> {
    listed["files"].as_array()?.iter().find(|f| {
        f["fileName"].as_str() == Some(name)
            && f["action"].as_str().is_none_or(|action| action == "upload")
    })
}

/// Whether a file's answer carries its retention (a list answer may not; `b2_get_file_info`
/// does for a key with `readFileRetentions`).
pub fn has_retention(file: &Value) -> bool {
    file["fileRetention"]["value"].is_object()
}

/// A native file checked as the S3 path checks an object: its size and `sha256` info, else
/// [`FailureCategory::ExistingDiffers`]; then an active Governance retention (`retainUntil`
/// after `now_ms`), else [`FailureCategory::NoRetention`].
pub fn check_file(
    file: &Value,
    sha256: &str,
    size: u64,
    now_ms: u64,
) -> Result<(), FailureCategory> {
    if file["contentLength"].as_u64() != Some(size)
        || file["fileInfo"]["sha256"].as_str() != Some(sha256)
    {
        return Err(FailureCategory::ExistingDiffers);
    }
    let retention = &file["fileRetention"];
    let value = &retention["value"];
    if retention["isClientAuthorizedToRead"] == Value::Bool(false)
        || !value["mode"]
            .as_str()
            .is_some_and(|m| m.eq_ignore_ascii_case("governance"))
        || !value["retainUntilTimestamp"]
            .as_u64()
            .is_some_and(|until| until > now_ms)
    {
        return Err(FailureCategory::NoRetention);
    }
    Ok(())
}

/// The value of `name` among the S3 `headers` [`super::object_headers`] gives.
fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// A content type B2 takes: the object's, or `application/octet-stream` when it has none.
fn content_type(headers: &[(String, String)]) -> String {
    header(headers, "content-type")
        .filter(|t| !t.trim().is_empty())
        .unwrap_or("application/octet-stream")
        .to_string()
}

/// The headers of a native `b2_upload_file` of `path`, beside its `Authorization` and
/// `Content-Length`, from the S3 put's [`super::object_headers`]: the encoded name, the type,
/// the bytes' SHA-1, B2-managed encryption, and as file info the SHA-256 (an S3 read shows it
/// as `x-amz-meta-sha256`), the download name (`b2-content-disposition`, the same value) and
/// the source's time when the S3 put would send it. No retention header: the bucket's default
/// applies, and the key cannot set one.
pub fn upload_headers(
    path: &str,
    headers: &[(String, String)],
    sha1_hex: &str,
) -> Vec<(String, String)> {
    let mut out = vec![
        ("X-Bz-File-Name".to_string(), encode(path)),
        ("Content-Type".to_string(), content_type(headers)),
        ("X-Bz-Content-Sha1".to_string(), sha1_hex.to_string()),
        (
            "X-Bz-Server-Side-Encryption".to_string(),
            "AES256".to_string(),
        ),
    ];
    for (info, s3) in INFO {
        if let Some(value) = header(headers, s3) {
            out.push((format!("X-Bz-Info-{info}"), encode(value)));
        }
    }
    out
}

/// The file info a native file carries, by the S3 header it comes from.
const INFO: [(&str, &str); 3] = [
    ("sha256", "x-amz-meta-sha256"),
    ("b2-content-disposition", "content-disposition"),
    ("modified", "x-amz-meta-modified"),
];

/// The body of a native `b2_start_large_file` of `path` in `bucket_id`, from the S3 put's
/// [`super::object_headers`]: the same type, file info and encryption as
/// [`upload_headers`], as JSON (not encoded).
pub fn start_large_body(bucket_id: &str, path: &str, headers: &[(String, String)]) -> Value {
    let mut info = serde_json::Map::new();
    for (name, s3) in INFO {
        if let Some(value) = header(headers, s3) {
            info.insert(name.to_string(), Value::String(value.to_string()));
        }
    }
    json!({
        "bucketId": bucket_id,
        "fileName": path,
        "contentType": content_type(headers),
        "fileInfo": info,
        "serverSideEncryption": {"mode": "SSE-B2", "algorithm": "AES256"},
    })
}
