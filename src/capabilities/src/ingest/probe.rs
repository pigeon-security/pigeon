//! What a credential write's probe answers (docs/plans/console-approvals-home.md, A3): each
//! step of checking a key, as a card's [`Check`], with the provider's own answer kept verbatim
//! and short in `code`. The readers here are pure, so the smoke suite feeds them recorded
//! answers; the requests are made by each write's module, which runs the same checks before it
//! stores anything ([`refuse`]), so `write_probe` and `write_make` never disagree.
//!
//! No check ever holds a secret's value: a reader is given the provider's answer, never the
//! key, and a provider's message is cut to one short printable line before it is kept.

use pigeon_core::s3;
use serde_json::{Value, json};
use worker::{Error, Result};

pub use crate::cards::{Check, Status};

/// The most of a provider's message kept in a check's `code`, in characters.
const QUOTE: usize = 160;

/// A probe's answer, as `write_probe` returns it.
pub fn answer(checks: Vec<Check>) -> Value {
    json!({ "checks": checks })
}

/// Refuses a write at its first failed check, in the check's words and the provider's code, so
/// a write made without a card says exactly what its card would have.
pub fn refuse(checks: &[Check]) -> Result<()> {
    match checks.iter().find(|c| c.status == Status::Fail) {
        None => Ok(()),
        Some(c) => Err(Error::RustError(match &c.code {
            Some(code) => format!("{} ({code})", c.text),
            None => c.text.clone(),
        })),
    }
}

/// Whether any check failed.
pub fn failed(checks: &[Check]) -> bool {
    checks.iter().any(|c| c.status == Status::Fail)
}

/// The usual word for an HTTP status, as a provider's code starts: `401 unauthorized`.
pub fn status_word(status: u16) -> String {
    let word = match status {
        200 => "ok",
        204 => "no content",
        301 | 302 | 307 | 308 => "redirect",
        400 => "bad request",
        401 => "unauthorized",
        403 => "forbidden",
        404 => "not found",
        409 => "conflict",
        429 => "too many requests",
        500 => "server error",
        502 => "bad gateway",
        503 => "unavailable",
        0 => return "no answer".into(),
        _ => "",
    };
    if word.is_empty() {
        status.to_string()
    } else {
        format!("{status} {word}")
    }
}

/// One short, printable line of a provider's words, never a URL or query (which might carry a
/// signed link): at most [`QUOTE`] characters.
pub fn quote(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty());
    let line = line.unwrap_or_default();
    let cut = ["http://", "https://", "?"]
        .iter()
        .filter_map(|m| line.find(m))
        .min()
        .unwrap_or(line.len());
    let kept: String = line[..cut]
        .chars()
        .filter(|c| !c.is_control())
        .take(QUOTE)
        .collect();
    kept.trim().to_string()
}

/// A provider's code: the status, then each part that is there, joined with ` · `.
/// `401 unauthorized · "not entitled" · key bucket: example-backup-bucket`.
pub fn code(status: u16, error: Option<&str>, message: Option<&str>, more: &[String]) -> String {
    let word = status_word(status);
    let mut parts = vec![word.clone()];
    // Backblaze's `unauthorized` beside `401 unauthorized` says nothing more.
    if let Some(e) = error
        .map(quote)
        .filter(|e| !e.is_empty() && !word.ends_with(e.as_str()))
    {
        parts.push(e);
    }
    if let Some(m) = message.map(quote).filter(|m| !m.is_empty()) {
        parts.push(format!("\u{201c}{m}\u{201d}"));
    }
    parts.extend(more.iter().filter(|m| !m.is_empty()).cloned());
    parts.join(" \u{b7} ")
}

/// The text of XML element `name` in `body`, the first one.
fn element<'b>(body: &'b str, name: &str) -> Option<&'b str> {
    let open = format!("<{name}>");
    let start = body.find(&open)? + open.len();
    let end = body[start..].find(&format!("</{name}>"))? + start;
    Some(body[start..end].trim()).filter(|t| !t.is_empty())
}

/// An S3 error answer's `Code` and `Message`, when it has them. The rest of the body (which can
/// name the key's id or the string signed) is not read.
pub fn s3_error(body: &str) -> (Option<String>, Option<String>) {
    (
        element(body, "Code").map(quote),
        element(body, "Message").map(quote),
    )
}

/// A JSON error answer's code and message: Backblaze's `{status, code, message}`, DigitalOcean's
/// `{id, message}`, Cloudflare's `{errors: [{code, message}]}`.
pub fn json_error(body: &str) -> (Option<String>, Option<String>) {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let v = v["errors"].get(0).unwrap_or(&v);
    let text = |x: &Value| match x {
        Value::String(s) => Some(quote(s)),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    let code = text(&v["code"]).or_else(|| text(&v["id"]));
    (code, text(&v["message"]))
}

/// The format check of a pair key, `ACCESS_KEY_ID:SECRET`, and the keys when it passes. Never
/// echoes either part.
pub fn pair(value: &str, max: usize) -> (Check, Option<s3::Keys>) {
    const LABEL: &str = "Format";
    if value.len() > max || value.chars().any(char::is_control) {
        let c = Check::new(
            "format",
            LABEL,
            Status::Fail,
            format!(
                "The key is not ACCESS_KEY_ID:SECRET: it is over {max} characters or holds a control character."
            ),
        );
        return (c, None);
    }
    match s3::parse_keys(value) {
        Ok(keys) => (
            Check::new("format", LABEL, Status::Ok, "ACCESS_KEY_ID:SECRET."),
            Some(keys),
        ),
        Err(e) => (
            Check::new(
                "format",
                LABEL,
                Status::Fail,
                format!("The key is not ACCESS_KEY_ID:SECRET: {e}"),
            ),
            None,
        ),
    }
}

/// The format check of a single token: printable ASCII, 1 to `max` characters; `prefix` names
/// the shape a provider's tokens start with, a warning when it differs.
pub fn token(value: &str, max: usize, prefix: Option<&str>) -> Check {
    const LABEL: &str = "Format";
    if value.is_empty() || value.len() > max || !value.bytes().all(|b| b.is_ascii_graphic()) {
        return Check::new(
            "format",
            LABEL,
            Status::Fail,
            format!(
                "The token must be 1 to {max} printable characters with no spaces; paste it again."
            ),
        );
    }
    match prefix {
        Some(p) if !value.starts_with(p) => Check::new(
            "format",
            LABEL,
            Status::Warn,
            format!("The token does not start with {p}, as this provider's tokens usually do."),
        ),
        Some(p) => Check::new("format", LABEL, Status::Ok, format!("{p}\u{2026}")),
        None => Check::new("format", LABEL, Status::Ok, "Printable, no spaces."),
    }
}

/// Where a check's request could not be sent at all.
pub fn unreachable(id: &str, label: &str, what: &str) -> Check {
    Check::new(
        id,
        label,
        Status::Fail,
        format!("{what} could not be reached. Check again in a minute."),
    )
    .code(status_word(0))
}

/// A check that did not run because one before it failed.
pub fn skipped(id: &str, label: &str, why: &str) -> Check {
    Check::new(id, label, Status::Pending, format!("Not run: {why}"))
}

// ---- Backblaze B2 ----

/// Backblaze's native authorization endpoint.
pub const B2_AUTHORIZE: &str = "https://api.backblazeb2.com/b2api/v4/b2_authorize_account";

/// What a B2 key may reach, as `b2_authorize_account` answers it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct B2Scope {
    /// The one bucket the key is restricted to, if it is.
    pub bucket: Option<String>,
    /// The file-name prefix it is restricted to, if any.
    pub prefix: Option<String>,
    pub capabilities: Vec<String>,
    pub s3_api_url: Option<String>,
}

/// The capabilities a read-only source key may hold.
const B2_READ: &[&str] = &[
    "listFiles",
    "readFiles",
    "listBuckets",
    "readBuckets",
    "readBucketEncryption",
    "readBucketRetentions",
    "readFileLegalHolds",
    "readFileRetentions",
];

/// `b2_authorize_account`'s answer (`status`, `body`) read for the approved `bucket` and `prefix`
/// at `endpoint` (the region's S3 API, `https://s3.<region>.backblazeb2.com`): the authorize
/// check and the scope check, and the key's scope when it authorized. `exact`: the key must be
/// limited to exactly that bucket and prefix, read-only (a key kept in the owning account, which
/// the Data Worker checks the same way before every run); otherwise a wider key is a warning.
pub fn b2_authorize(
    status: u16,
    body: &str,
    endpoint: &str,
    bucket: &str,
    prefix: &str,
    exact: bool,
) -> (Vec<Check>, Option<B2Scope>) {
    const LABEL: &str = "b2_authorize_account";
    if status != 200 {
        let (error, message) = json_error(body);
        let c = Check::new(
            "authorize",
            LABEL,
            Status::Fail,
            "Backblaze did not accept the key: check that the key ID and application key are \
             pasted whole and that the key has not been deleted.",
        )
        .code(code(status, error.as_deref(), message.as_deref(), &[]));
        return (
            vec![
                c,
                skipped("scope", "Key scope", "Backblaze did not authorize the key."),
            ],
            None,
        );
    }
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let storage = &v["apiInfo"]["storageApi"];
    let allowed = &storage["allowed"];
    let buckets: Vec<String> = allowed["buckets"]
        .as_array()
        .map(|b| {
            b.iter()
                .filter_map(|x| x["name"].as_str().map(str::to_string))
                .collect()
        })
        .or_else(|| allowed["bucketName"].as_str().map(|n| vec![n.to_string()]))
        .unwrap_or_default();
    let scope = B2Scope {
        bucket: match buckets.as_slice() {
            [one] => Some(one.clone()),
            _ => None,
        },
        prefix: allowed["namePrefix"].as_str().map(str::to_string),
        capabilities: allowed["capabilities"]
            .as_array()
            .map(|c| {
                c.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        s3_api_url: storage["s3ApiUrl"].as_str().map(str::to_string),
    };
    let region = scope
        .s3_api_url
        .as_deref()
        .and_then(|u| u.strip_prefix("https://s3."))
        .and_then(|u| u.strip_suffix(".backblazeb2.com"))
        .unwrap_or("unknown");
    let mut checks = vec![
        Check::new(
            "authorize",
            LABEL,
            Status::Ok,
            format!(
                "200 \u{b7} region {region} \u{b7} {}.",
                if scope.capabilities.is_empty() {
                    "no capabilities listed".to_string()
                } else {
                    scope.capabilities.join(", ")
                }
            ),
        )
        .code(status_word(200)),
    ];
    let where_ = |b: &str| match scope.prefix.as_deref() {
        Some(p) if !p.is_empty() => format!("{b}/{p}"),
        _ => b.to_string(),
    };
    let asked = if prefix.is_empty() {
        bucket.to_string()
    } else {
        format!("{bucket}/{prefix}")
    };
    let mut facts = Vec::new();
    if let Some(b) = &scope.bucket {
        facts.push(format!("key bucket: {}", where_(b)));
    } else if buckets.len() > 1 {
        facts.push(format!("key buckets: {}", buckets.join(", ")));
    } else {
        facts.push("key bucket: all".into());
    }
    let scope_code = code(200, None, None, &facts);
    let other_bucket = scope.bucket.as_deref().is_some_and(|b| b != bucket)
        || (buckets.len() > 1 && !buckets.iter().any(|b| b == bucket));
    let writes: Vec<&String> = scope
        .capabilities
        .iter()
        .filter(|c| !B2_READ.contains(&c.as_str()))
        .collect();
    let reads = ["listFiles", "readFiles"]
        .iter()
        .all(|c| scope.capabilities.iter().any(|x| x == c));
    let prefix_ok = match scope.prefix.as_deref() {
        None | Some("") => !exact || prefix.is_empty(),
        Some(p) => {
            if exact {
                p == prefix
            } else {
                prefix.starts_with(p)
            }
        }
    };
    let region_ok = scope.s3_api_url.as_deref() == Some(endpoint);
    let check = if other_bucket {
        Check::new(
            "scope",
            "Key scope",
            Status::Fail,
            format!(
                "This key only covers {}, not the approved {asked}. Make a key for the bucket {bucket}.",
                scope
                    .bucket
                    .as_deref()
                    .map_or_else(|| buckets.join(", "), where_)
            ),
        )
    } else if !region_ok {
        Check::new(
            "scope",
            "Key scope",
            Status::Fail,
            format!(
                "The key's account is in region {region}, not the approved connection's endpoint {endpoint}."
            ),
        )
    } else if !reads {
        Check::new(
            "scope",
            "Key scope",
            Status::Fail,
            "The key lacks listFiles or readFiles, so it cannot read the bucket. Make a read-only key with both.",
        )
    } else if !prefix_ok {
        Check::new(
            "scope",
            "Key scope",
            Status::Fail,
            format!(
                "The key is limited to the prefix {}, which does not cover the approved {asked}.",
                scope.prefix.as_deref().unwrap_or("(none)")
            ),
        )
    } else if exact && (scope.bucket.is_none() || !writes.is_empty()) {
        Check::new(
            "scope",
            "Key scope",
            Status::Fail,
            format!(
                "A key kept in the owning account must be read-only and limited to exactly {asked}{}.",
                if writes.is_empty() {
                    String::new()
                } else {
                    format!(" (it may also {})", join_words(&writes))
                }
            ),
        )
    } else if scope.bucket.is_none() || !writes.is_empty() {
        Check::new(
            "scope",
            "Key scope",
            Status::Warn,
            format!(
                "The key reaches more than {asked}{}; a read-only key for the bucket alone is safer.",
                if writes.is_empty() {
                    String::new()
                } else {
                    format!(" and may also {}", join_words(&writes))
                }
            ),
        )
    } else {
        Check::new(
            "scope",
            "Key scope",
            Status::Ok,
            format!("Read-only, limited to {}.", where_(bucket)),
        )
    };
    checks.push(check.code(scope_code));
    (checks, Some(scope))
}

fn join_words(words: &[&String]) -> String {
    words
        .iter()
        .map(|w| w.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

// ---- reading the approved prefix ----

/// The bounded S3 listing of the approved `bucket` and `prefix` (`status`, `body`), read as the
/// `read-prefix` check. `provider` names it in the sentence; `key_bucket`, when the provider
/// said which bucket the key is limited to, is named in the code.
pub fn read_prefix(
    provider: &str,
    status: u16,
    body: &str,
    bucket: &str,
    prefix: &str,
    key_bucket: Option<&str>,
) -> Check {
    const LABEL: &str = "Read the approved bucket prefix";
    let asked = if prefix.is_empty() {
        format!("the bucket {bucket}")
    } else {
        format!("{bucket}, prefix {prefix}")
    };
    let mut more = vec![format!("bucket: {bucket}")];
    if !prefix.is_empty() {
        more.push(format!("prefix: {prefix}"));
    }
    if let Some(k) = key_bucket.filter(|k| *k != bucket) {
        more.push(format!("key bucket: {k}"));
    }
    if status == 200 {
        return match s3::parse_list_objects(body) {
            Ok(listing) => Check::new(
                "read-prefix",
                LABEL,
                Status::Ok,
                format!(
                    "{provider} listed {asked}: {}.",
                    match listing.objects.len() {
                        0 => "no objects yet".to_string(),
                        1 => "1 object in the first page".to_string(),
                        n => format!("{n} objects in the first page"),
                    }
                ),
            )
            .code(code(200, None, None, &more)),
            Err(_) => Check::new(
                "read-prefix",
                LABEL,
                Status::Fail,
                format!("{provider} answered the listing of {asked} with something that is not a bucket listing."),
            )
            .code(code(200, None, None, &more)),
        };
    }
    let (error, message) = s3_error(body);
    let why = match (status, error.as_deref()) {
        (_, Some("NoSuchBucket")) | (404, _) => format!(
            "{provider} has no bucket {bucket} at this connection's region; check the bucket and region."
        ),
        (_, Some("InvalidAccessKeyId")) => {
            format!("{provider} does not know this key ID; check the key was pasted whole.")
        }
        (_, Some("SignatureDoesNotMatch")) => {
            format!("{provider} refused the secret part of the key; paste it again.")
        }
        _ => match key_bucket.filter(|k| *k != bucket) {
            Some(k) => format!(
                "{provider} refused a listing of {asked}. This key only covers the bucket {k}."
            ),
            None => format!(
                "{provider} refused a listing of {asked}: the key does not allow reading it."
            ),
        },
    };
    // The S3 `Message` is left out: it can echo request details, such as the key ID
    // (`provider_refusal`'s rule). The status and the provider's error code say enough.
    let _ = message;
    Check::new("read-prefix", LABEL, Status::Fail, why).code(code(
        status,
        error.as_deref(),
        None,
        &more,
    ))
}

// ---- DigitalOcean ----

/// `GET /v2/account` with a token (`status`, `body`), read for the approved `team`: the
/// `account` check. The account's email is never kept.
pub fn digitalocean_account(status: u16, body: &str, team: &str) -> Check {
    const LABEL: &str = "GET /v2/account";
    if status != 200 {
        let (error, message) = json_error(body);
        let why = if status == 401 {
            "DigitalOcean did not accept the token: it is mistyped, expired or revoked."
        } else if status == 403 {
            "DigitalOcean accepted the token but it may not read the account: add the account:read scope."
        } else {
            "DigitalOcean did not answer the account check."
        };
        return Check::new("account", LABEL, Status::Fail, why).code(code(
            status,
            error.as_deref(),
            message.as_deref(),
            &[],
        ));
    }
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let account = &v["account"];
    let got = account["team"]["uuid"].as_str().unwrap_or("");
    let name = account["team"]["name"].as_str().map(quote);
    let state = account["status"].as_str().unwrap_or("unknown");
    let limit = account["droplet_limit"].as_u64();
    let mut facts = vec![format!(
        "team: {}",
        if got.is_empty() { "none" } else { got }
    )];
    if let Some(n) = &name {
        facts.push(format!("\u{201c}{n}\u{201d}"));
    }
    let code = code(200, None, None, &facts);
    if got != team {
        return Check::new(
            "account",
            LABEL,
            Status::Fail,
            format!(
                "The token belongs to another team than the approved {team}: make it in that team."
            ),
        )
        .code(code);
    }
    let words = format!(
        "Team {}{}, {state}{}.",
        name.map_or_else(String::new, |n| format!("\u{201c}{n}\u{201d} ")),
        team,
        limit.map_or_else(String::new, |l| format!(", Droplet limit {l}"))
    );
    let status = if state == "active" {
        Status::Ok
    } else {
        Status::Warn
    };
    Check::new("account", LABEL, status, words).code(code)
}

/// `GET /v2/account` with `token`, read for the approved `team` ([`digitalocean_account`]).
pub async fn digitalocean_token(token: &str, team: &str) -> Check {
    match super::net::http(
        worker::Method::Get,
        "https://api.digitalocean.com/v2/account",
        &[("authorization", format!("Bearer {token}"))],
        None,
    )
    .await
    {
        Ok((status, body)) => digitalocean_account(status, &body, team),
        Err(_) => unreachable("account", "GET /v2/account", "DigitalOcean"),
    }
}

/// The `slot` check of a credential stored in the linked account's Secrets Store: `ready` is
/// whether the slot is the instance's own and the link may write a store there.
pub fn linked_slot(slot: &str, ready: Result<()>) -> Check {
    const LABEL: &str = "Where it is kept";
    match ready {
        Ok(()) => Check::new(
            "slot",
            LABEL,
            Status::Ok,
            format!("Stored as {slot} in the linked account's Secrets Store."),
        ),
        Err(e) => Check::new("slot", LABEL, Status::Fail, e.to_string()),
    }
    .code(format!("slot: {slot}"))
}

/// A check from a step whose own error is the provider's answer: `ok` with `done`, or `fail`
/// with `failed` and the error's words as the code.
pub fn from_result(id: &str, label: &str, r: Result<()>, done: &str, failed: &str) -> Check {
    match r {
        Ok(()) => Check::new(id, label, Status::Ok, done),
        Err(e) => Check::new(id, label, Status::Fail, failed).code(quote(&e.to_string())),
    }
}

/// The `connection` check of an ingest plan's card: `data_ingest_connection_verify` of the
/// connection the plan reads, as it answered (`Err`: its refusal, the provider's words kept).
pub fn plan_connection(name: &str, verified: std::result::Result<&Value, String>) -> Check {
    const LABEL: &str = "Bucket connection";
    match verified {
        Ok(v) if v["verified"] == true => Check::new(
            "connection",
            LABEL,
            Status::Ok,
            format!("The saved key for {name} reads its approved bucket prefix."),
        ),
        // Kept in the owning account: the Data Worker's own read answered.
        Ok(v) => match v["error"].as_str().or(v["message"].as_str()) {
            Some(why) => Check::new(
                "connection",
                LABEL,
                Status::Fail,
                format!("The key for {name} did not read its approved bucket prefix."),
            )
            .code(quote(why)),
            None => Check::new(
                "connection",
                LABEL,
                Status::Ok,
                format!("The key for {name} in the owning account answered its check."),
            ),
        },
        Err(why) => Check::new(
            "connection",
            LABEL,
            Status::Fail,
            format!("The key for {name} did not pass its check: the plan could not read it."),
        )
        .code(quote(&why)),
    }
}

/// The `multipart` check of an ingest plan's card, from `data_ingest_multipart_check`'s answer:
/// none where large-file uploads are not offered; a warning while objects over 16 MiB would be
/// skipped (no key, a key not bound yet, or a failed canary), since the plan still runs.
pub fn plan_multipart(checked: std::result::Result<&Value, String>) -> Option<Check> {
    const LABEL: &str = "Large-file uploads";
    let v = match checked {
        Ok(v) => v,
        Err(why) => {
            return Some(
                Check::new(
                    "multipart",
                    LABEL,
                    Status::Warn,
                    "Large-file uploads are not ready: this plan skips objects over 16 MiB.",
                )
                .code(quote(&why)),
            );
        }
    };
    if v["available"] == false {
        return None;
    }
    let note = v["note"].as_str().unwrap_or_default();
    Some(match v["state"].as_str() {
        Some("verified") => Check::new(
            "multipart",
            LABEL,
            Status::Ok,
            "The Data Worker's canary passed: this plan writes objects over 16 MiB.",
        ),
        Some("saved") => Check::new(
            "multipart",
            LABEL,
            Status::Warn,
            "The large-file key is saved but not bound yet: this plan skips objects over 16 MiB.",
        )
        .code(quote(note)),
        _ => Check::new(
            "multipart",
            LABEL,
            Status::Warn,
            "The Data Worker's canary failed: this plan skips objects over 16 MiB.",
        )
        .code(quote(&v["canary"].to_string())),
    })
}
