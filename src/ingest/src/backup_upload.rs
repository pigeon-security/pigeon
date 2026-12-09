//! The pure parts of a B2 backup upload (docs/plans/backblaze-backup.md): the headers each
//! request with a body sends, and the redacted reason a refused request leaves in its receipt.
//!
//! The backup bucket has default Governance Object Lock retention. An S3-compatible store
//! refuses a PutObject or UploadPart into such a bucket without an integrity header, so every
//! upload with a body carries `content-md5`, signed with the rest (SigV4 signs every header
//! the Data Worker sends).

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use md5::{Digest, Md5};

use crate::audit::{FailureCategory, FailureReason};

/// `content-md5`: the base64 of the MD5 digest of exactly `body`.
pub fn content_md5(body: &[u8]) -> String {
    STANDARD.encode(Md5::digest(body))
}

/// The metadata a backup object carries: its SHA-256, its R2 key (base64url, unpadded),
/// a private ACL and B2-managed encryption. Sent on the single PUT and on starting a
/// multipart upload.
pub fn metadata(source: &str, sha: &str) -> Vec<(String, String)> {
    vec![
        ("x-amz-meta-sha256".into(), sha.to_string()),
        (
            "x-amz-meta-pigeon-r2-key".into(),
            URL_SAFE_NO_PAD.encode(source.as_bytes()),
        ),
        ("x-amz-acl".into(), "private".into()),
        ("x-amz-server-side-encryption".into(), "AES256".into()),
    ]
}

/// The headers of a single-request PutObject of `body`: the metadata and its `content-md5`.
pub fn put_headers(source: &str, sha: &str, body: &[u8]) -> Vec<(String, String)> {
    let mut headers = metadata(source, sha);
    headers.push(("content-md5".into(), content_md5(body)));
    headers
}

/// The headers of one UploadPart of `body`: its `content-md5`.
pub fn part_headers(body: &[u8]) -> Vec<(String, String)> {
    vec![("content-md5".into(), content_md5(body))]
}

/// The `<Code>` of an S3 `<Error>` body, fit for a receipt. Never its `<Message>`, which
/// can echo a bucket or object name.
pub fn error_code(xml: &str) -> Option<String> {
    let start = xml.find("<Code>")? + "<Code>".len();
    let len = xml[start..].find("</Code>")?;
    FailureReason::clean_code(&xml[start..start + len])
}

/// The `<Message>` of an S3 `<Error>` body, unescaped and on one line. It can echo an object
/// name: keep it out of receipts, and redact it ([`crate::export::redact_detail`]) before it
/// goes anywhere but the Worker's log.
pub fn error_message(xml: &str) -> Option<String> {
    let start = xml.find("<Message>")? + "<Message>".len();
    let len = xml[start..].find("</Message>")?;
    let message = xml[start..start + len]
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    let message = message.split_whitespace().collect::<Vec<_>>().join(" ");
    (!message.is_empty()).then_some(message)
}

/// The `<Code>`s of a 400 that are transient: the body arrived short, or too slowly.
pub const TRANSIENT_400_CODES: &[&str] = &["IncompleteBody", "RequestTimeout"];

/// The reason for a B2 answer outside 2xx: unavailable for 408, 429, 5xx and a 400 whose code
/// is in [`TRANSIENT_400_CODES`], else refused, with the status and the error body's code.
pub fn b2_failure(status: u16, body: &str) -> FailureReason {
    let code = error_code(body);
    let transient_400 = status == 400
        && code
            .as_deref()
            .is_some_and(|c| TRANSIENT_400_CODES.contains(&c));
    let category = if status == 408 || status == 429 || status >= 500 || transient_400 {
        FailureCategory::B2Unavailable
    } else {
        FailureCategory::B2Refused
    };
    FailureReason {
        category,
        status: (100..=599).contains(&status).then_some(status),
        code,
    }
}

/// The backup destination, verified at most once per queue batch: the first message that
/// needs it runs the check (authorize, ACL, Object Lock) and every later message of the batch
/// reuses its answer. A refused check fails each of them with a `config` reason.
#[derive(Default)]
pub enum Verified<T> {
    #[default]
    Unchecked,
    Ready(T),
    Refused(FailureReason),
}

impl<T> Verified<T> {
    /// The verified destination, running `verify` only if this batch has not yet.
    pub async fn get<F, Fut>(&mut self, verify: F) -> Result<&T, FailureReason>
    where
        F: FnOnce() -> Fut,
        Fut: core::future::Future<Output = Result<T, FailureReason>>,
    {
        if matches!(self, Self::Unchecked) {
            *self = match verify().await {
                Ok(target) => Self::Ready(target),
                Err(reason) => Self::Refused(FailureReason {
                    category: FailureCategory::Config,
                    ..reason
                }),
            };
        }
        match self {
            Self::Ready(target) => Ok(target),
            Self::Refused(reason) => Err(reason.clone()),
            Self::Unchecked => Err(FailureReason::new(FailureCategory::Config)),
        }
    }
}
