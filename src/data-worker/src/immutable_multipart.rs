//! Worker-owned staging and atomic publication of an admitted Data blob.
//!
//! The R2 binding handles upload creation and part writes. Only the signed R2 S3 completion can
//! publish it, with a mandatory create-only condition. The client never receives an upload ID
//! or an S3 credential.

use std::collections::HashMap;
use std::future::Future;

use pigeon_core::{s3, webauthn};
use pigeon_ingest::backup_digest::BackupDigest;
use pigeon_ingest::datastore;
use pigeon_ingest::immutable_multipart::{
    self as multipart, CANARY_BYTES, CANARY_RESULT, Completion, PARALLEL, PART_BYTES,
    PREFIX_HEADER, PartAction, Reconciliation, Saved, Slot, Started, Write, canary_part,
    canary_sha256, completion_headers, is_canary_key, reconcile,
};
use serde::Deserialize;
use serde_json::json;
use worker::{
    Bucket, D1Database, Env, Error, Fetch, Headers, Method, Request, RequestInit, RequestRedirect,
    Response, Result,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credential {
    account: String,
    bucket: String,
    keys: String,
}

struct Publisher {
    endpoint: s3::Endpoint,
    bucket: String,
    keys: s3::Keys,
}

impl Publisher {
    async fn open(env: &Env) -> Result<Self> {
        // Account and bucket are derived from the provisioned binding by the instance planner.
        // The credential remains in the same account's Worker secret store.
        let account = env.var("INGEST_R2_ACCOUNT")?.to_string();
        let bucket = env.var("INGEST_R2_BUCKET")?.to_string();
        let raw = env
            .secret_store("INGEST_R2_PUBLISH")?
            .get()
            .await?
            .ok_or_else(|| fail("the Data Worker has no multipart publishing credential"))?;
        let fingerprint = env.var("INGEST_R2_PUBLISH_SHA256")?.to_string();
        if datastore::sha256_hex(raw.as_bytes()) != fingerprint {
            return Err(fail("the multipart publishing credential changed"));
        }
        let credential: Credential = serde_json::from_str(&raw)
            .map_err(|_| fail("invalid multipart publishing credential"))?;
        if credential.account != account
            || credential.bucket != bucket
            || account.len() != 32
            || !account
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || !(3..=63).contains(&bucket.len())
            || !bucket
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(fail(
                "the multipart publisher does not match the approved Data bucket",
            ));
        }
        Ok(Self {
            endpoint: s3::Endpoint {
                base: format!("https://{account}.r2.cloudflarestorage.com"),
                region: "auto".into(),
            },
            bucket,
            keys: s3::parse_keys(&credential.keys)?,
        })
    }

    /// Signs the create-only completion with the bound parent key itself (multipart-enable.md,
    /// "Completion signing"). That key is limited to object read/write on this one bucket and
    /// exists only in this Worker, which already held its secret; a locally derived temporary
    /// credential narrowed nothing a compromised Worker could not undo, and R2 refused it.
    /// Answers R2's status and error code, never the body's text.
    async fn complete(&self, key: &str, id: &str, xml: &str) -> Result<Completion> {
        let path = s3::object_path(&self.bucket, key);
        let query = [("uploadId".into(), id.to_string())];
        let now = worker::js_sys::Date::now();
        let signed = s3::sign(
            "POST",
            &self.endpoint,
            &path,
            &query,
            &completion_headers(),
            &datastore::sha256_hex(xml.as_bytes()),
            &self.keys,
            &s3::amz_date(now),
        );
        let headers = Headers::new();
        for (name, value) in signed.iter().filter(|(name, _)| name != "host") {
            headers.set(name, value)?;
        }
        let mut init = RequestInit::new();
        init.with_method(Method::Post)
            .with_redirect(RequestRedirect::Manual)
            .with_headers(headers)
            .with_body(Some(
                worker::js_sys::Uint8Array::from(xml.as_bytes()).into(),
            ));
        let url = format!(
            "{}{path}?uploadId={}",
            self.endpoint.base,
            s3::uri_encode(id, true),
        );
        let mut response = Fetch::Request(Request::new_with_init(&url, &init)?)
            .send()
            .await?;
        let status = response.status_code();
        let body = response.text().await.unwrap_or_default();
        Ok(Completion::of(status, &body))
    }
}

/// Why the completion request got no answer from R2, safe to show: cut at the first URL or
/// query (which would carry the upload ID), limited to printable ASCII and 160 characters.
fn transport_detail(error: &Error) -> String {
    let text = error.to_string();
    let cut = ["http://", "https://", "?"]
        .iter()
        .filter_map(|m| text.find(m))
        .min()
        .unwrap_or(text.len());
    let detail: String = text[..cut]
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(160)
        .collect();
    let detail = detail.trim();
    if detail.is_empty() {
        "transport error".into()
    } else {
        detail.into()
    }
}

fn fail(message: &str) -> Error {
    Error::RustError(message.into())
}

fn reply(code: u16, state: &str) -> Result<Response> {
    Ok(Response::from_json(&json!({ "state": state }))?.with_status(code))
}

fn encode(saved: &Saved) -> Result<String> {
    serde_json::to_string(saved).map_err(|_| fail("could not encode the upload checkpoint"))
}

async fn load(db: &D1Database, slot: &str) -> Result<Option<(String, Saved)>> {
    let raw = db
        .prepare("SELECT body FROM ingest_multipart WHERE id = ?1")
        .bind(&[crate::store::js(&json!(slot))])?
        .first::<String>(Some("body"))
        .await?;
    raw.map(|raw| {
        let saved = serde_json::from_str(&raw).map_err(|_| fail("invalid upload checkpoint"))?;
        Ok((raw, saved))
    })
    .transpose()
}

async fn replace(db: &D1Database, slot: &str, previous: &str, next: &Saved) -> Result<bool> {
    replace_raw(db, slot, previous, &encode(next)?).await
}

async fn replace_raw(db: &D1Database, slot: &str, previous: &str, next: &str) -> Result<bool> {
    let changed = crate::store::run_changes(
        db,
        "UPDATE ingest_multipart SET body = ?1 WHERE id = ?2 AND body = ?3",
        &[
            crate::store::js(&json!(next)),
            crate::store::js(&json!(slot)),
            crate::store::js(&json!(previous)),
        ],
    )
    .await?;
    Ok(changed == 1)
}

async fn head(bucket: &Bucket, write: &Write) -> Result<Reconciliation> {
    let Some(object) = bucket.head(write.key()).await? else {
        return Ok(Reconciliation::Unresolved);
    };
    let metadata = object.custom_metadata()?;
    Ok(reconcile(
        write,
        Some((
            object.size(),
            metadata.get("sha256").map(String::as_str),
            metadata.get("write-id").map(String::as_str),
        )),
    ))
}

/// The D1 row and R2 bucket of one slot, for [`multipart::start`].
struct D1Slot<'a> {
    db: &'a D1Database,
    bucket: &'a Bucket,
    slot: &'a str,
}

impl multipart::Slot for D1Slot<'_> {
    type Error = Error;

    async fn load(&self) -> Result<Option<(String, Saved)>> {
        load(self.db, self.slot).await
    }

    async fn insert(&self, body: &str) -> Result<bool> {
        let changed = crate::store::run_changes(
            self.db,
            "INSERT OR IGNORE INTO ingest_multipart (id, body) VALUES (?1, ?2)",
            &[
                crate::store::js(&json!(self.slot)),
                crate::store::js(&json!(body)),
            ],
        )
        .await?;
        Ok(changed == 1)
    }

    async fn replace(&self, previous: &str, next: &str) -> Result<bool> {
        replace_raw(self.db, self.slot, previous, next).await
    }

    async fn remove(&self, previous: &str) -> Result<()> {
        self.db
            .prepare("DELETE FROM ingest_multipart WHERE id = ?1 AND body = ?2")
            .bind(&[
                crate::store::js(&json!(self.slot)),
                crate::store::js(&json!(previous)),
            ])?
            .run()
            .await?;
        Ok(())
    }

    async fn head(&self, write: &Write) -> Result<Reconciliation> {
        head(self.bucket, write).await
    }

    async fn create(&self, write: &Write) -> Result<String> {
        let metadata = HashMap::from([
            ("sha256".to_string(), write.sha256.clone()),
            ("write-id".to_string(), write.write_id.clone()),
        ]);
        let upload = self
            .bucket
            .create_multipart_upload(write.key())
            .custom_metadata(metadata)
            .execute()
            .await?;
        Ok(upload.upload_id().await)
    }

    async fn abort(&self, write: &Write, id: &str) -> Result<()> {
        self.bucket
            .resume_multipart_upload(write.key(), id)?
            .abort()
            .await
    }
}

/// `multipart-start`: [`multipart::start`] over the slot's D1 row, which reclaims a slot left
/// starting by a request that died (docs/plans/ingest-fast-small.md, slice 1).
async fn start<F, R>(
    db: &D1Database,
    bucket: &Bucket,
    slot: &str,
    write: Option<Write>,
    reserve: F,
) -> Result<Response>
where
    F: FnOnce(u64) -> R,
    R: Future<Output = Result<bool>>,
{
    let Some(write) = write else {
        return reply(400, "invalid multipart blob");
    };
    let now = worker::js_sys::Date::now() as u64;
    let started = multipart::start(&D1Slot { db, bucket, slot }, write, now, reserve).await?;
    match started {
        Started::Open => open_reply(),
        other => {
            let (status, state) = other.reply();
            reply(status, state)
        }
    }
}

/// An open upload's answer: it takes up to [`PARALLEL`] parts at once, each with its prefix
/// state (docs/plans/ingest-head-of-line.md, slice b). An older runner ignores `parallel`.
fn open_reply() -> Result<Response> {
    Ok(Response::from_json(&json!({ "state": "open", "parallel": PARALLEL }))?.with_status(200))
}

/// Times a part request reloads its checkpoint and applies its change again after another
/// part of the same upload changed it first.
const CAS_TRIES: u32 = 8;

async fn part(
    request: &mut Request,
    db: &D1Database,
    bucket: &Bucket,
    slot: &str,
) -> Result<Response> {
    let number = request
        .headers()
        .get("x-ingest-part")?
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or_default();
    let length = request
        .headers()
        .get("content-length")?
        .and_then(|s| s.parse::<u64>().ok());
    // The SHA-256 state before the part, from a sender that sends parts concurrently.
    let prefix = match request.headers().get(PREFIX_HEADER)? {
        None => None,
        Some(hex) => match number
            .checked_sub(1)
            .and_then(|before| BackupDigest::from_state_hex(&hex, u64::from(before) * PART_BYTES))
        {
            Some(prefix) => Some(prefix),
            None => return reply(400, "invalid part prefix state"),
        },
    };
    let Some((_, Saved::Open { checkpoint, .. })) = load(db, slot).await? else {
        return reply(404, "no open upload");
    };
    let Some(expected) = checkpoint.part_bytes(number) else {
        return reply(400, "invalid part number");
    };
    if length != Some(expected) {
        return reply(413, "part length does not match its admitted range");
    }
    // Reading a bounded stream avoids trusting the caller's declared HTTP length.
    use futures_util::StreamExt;
    let mut stream = request.stream()?;
    let mut bytes = Vec::with_capacity(expected as usize);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if bytes.len() as u64 + chunk.len() as u64 > expected {
            return reply(413, "part exceeds its admitted range");
        }
        bytes.extend_from_slice(&chunk);
    }
    put_part(db, bucket, slot, number, bytes, prefix).await
}

/// Pins, uploads and confirms part `number` of the open upload in `slot`. Parts of one upload
/// may arrive concurrently: each proves its bytes once, and on a checkpoint changed by another
/// part reloads it and applies its own change again, a few times, before asking for a retry.
async fn put_part(
    db: &D1Database,
    bucket: &Bucket,
    slot: &str,
    number: u32,
    bytes: Vec<u8>,
    prefix: Option<BackupDigest>,
) -> Result<Response> {
    let Some((
        mut before,
        Saved::Open {
            mut id,
            mut checkpoint,
        },
    )) = load(db, slot).await?
    else {
        return reply(404, "no open upload");
    };
    let Some(proof) = checkpoint.prove(number, &bytes, prefix) else {
        return reply(409, "part sequence, size or digest does not match");
    };
    // Pin before the provider write.
    let mut tries = 0;
    loop {
        match checkpoint.pin_proof(&proof) {
            Some(PartAction::Replay) => return reply(200, "confirmed"),
            Some(PartAction::Upload) => {}
            None => return reply(409, "part sequence, size or digest does not match"),
        }
        let pinned = Saved::Open { id, checkpoint };
        let raw = encode(&pinned)?;
        let written = raw == before || replace(db, slot, &before, &pinned).await?;
        let Saved::Open {
            id: i,
            checkpoint: c,
        } = pinned
        else {
            return Err(fail("invalid pinned checkpoint"));
        };
        (id, checkpoint) = (i, c);
        if written {
            before = raw;
            break;
        }
        tries += 1;
        if tries >= CAS_TRIES {
            return reply(409, "multipart checkpoint advanced, retry the same part");
        }
        let Some((
            b,
            Saved::Open {
                id: i,
                checkpoint: c,
            },
        )) = load(db, slot).await?
        else {
            return reply(404, "no open upload");
        };
        (before, id, checkpoint) = (b, i, c);
    }
    let upload = bucket.resume_multipart_upload(checkpoint.write.key(), &id)?;
    let uploaded = upload
        .upload_part(
            u16::try_from(number).map_err(|_| fail("invalid part number"))?,
            bytes,
        )
        .await?;
    let etag = uploaded.etag();
    let mut tries = 0;
    loop {
        checkpoint
            .confirm_proof(&proof, &etag)
            .ok_or_else(|| fail("R2 returned an invalid part receipt"))?;
        let confirmed = Saved::Open { id, checkpoint };
        if replace(db, slot, &before, &confirmed).await? {
            return reply(200, "confirmed");
        }
        tries += 1;
        if tries >= CAS_TRIES {
            return reply(409, "multipart checkpoint advanced, retry the same part");
        }
        let Some((
            b,
            Saved::Open {
                id: i,
                checkpoint: c,
            },
        )) = load(db, slot).await?
        else {
            return reply(404, "no open upload");
        };
        (before, id, checkpoint) = (b, i, c);
    }
}

async fn complete(
    db: &D1Database,
    bucket: &Bucket,
    publisher: &Publisher,
    slot: &str,
) -> Result<Response> {
    let Some((before, saved)) = load(db, slot).await? else {
        return reply(404, "no open upload");
    };
    let (id, checkpoint) = match saved {
        Saved::Published { write } => {
            return if head(bucket, &write).await? == Reconciliation::Ours {
                reply(200, "published")
            } else {
                reply(409, "published object could not be confirmed")
            };
        }
        Saved::Open { id, checkpoint } => (id, checkpoint),
        _ => return reply(409, "upload is not ready"),
    };
    let Some(xml) = checkpoint.completion_xml() else {
        return reply(409, "upload is not ready");
    };
    // A transport failure is as ambiguous as a 5xx: only the object's metadata can tell.
    let (receipt, failure) = match publisher.complete(&checkpoint.write.key(), &id, &xml).await {
        Ok(answer) => (Some(answer), None),
        Err(e) => (None, Some(transport_detail(&e))),
    };
    let definitive = receipt.as_ref().is_some_and(Completion::definitive);
    match head(bucket, &checkpoint.write).await? {
        Reconciliation::Ours => {
            replace(
                db,
                slot,
                &before,
                &Saved::Published {
                    write: checkpoint.write,
                },
            )
            .await?;
            reply(200, "published")
        }
        Reconciliation::AlreadyPresent => {
            if !definitive {
                // R2's documented 409 does not abort the upload. Cancel only our staging ID.
                bucket
                    .resume_multipart_upload(checkpoint.write.key(), &id)?
                    .abort()
                    .await?;
            }
            replace(
                db,
                slot,
                &before,
                &Saved::Closed {
                    write: checkpoint.write,
                },
            )
            .await?;
            reply(412, "destination already exists")
        }
        Reconciliation::Unresolved if definitive => {
            // A definitive NoSuchUpload or failed precondition cannot later publish this ID.
            replace(
                db,
                slot,
                &before,
                &Saved::Closed {
                    write: checkpoint.write,
                },
            )
            .await?;
            reply(409, "upload no longer exists")
        }
        // The upload stays open: a retry once the cause is fixed can still publish it.
        Reconciliation::Unresolved => match receipt {
            Some(answer) if answer.refused() => {
                reply(502, &format!("completion refused: {}", answer.detail()))
            }
            Some(answer) => reply(
                503,
                &format!(
                    "completion unresolved ({}), retry the same upload",
                    answer.detail()
                ),
            ),
            None => reply(
                503,
                &format!(
                    "completion unresolved (no answer from R2: {}), retry the same upload",
                    failure.as_deref().unwrap_or("unknown")
                ),
            ),
        },
    }
}

async fn abort(db: &D1Database, bucket: &Bucket, slot: &str) -> Result<Response> {
    let Some((raw, Saved::Open { id, checkpoint })) = load(db, slot).await? else {
        return reply(409, "no open upload");
    };
    bucket
        .resume_multipart_upload(checkpoint.write.key(), &id)?
        .abort()
        .await?;
    if head(bucket, &checkpoint.write).await? == Reconciliation::Ours {
        replace(
            db,
            slot,
            &raw,
            &Saved::Published {
                write: checkpoint.write,
            },
        )
        .await?;
        return reply(200, "published");
    }
    replace(
        db,
        slot,
        &raw,
        &Saved::Closed {
            write: checkpoint.write,
        },
    )
    .await?;
    reply(200, "closed")
}

/// Configuration discovery only. This does not verify a live provider write.
pub async fn configured(env: &Env) -> bool {
    let Ok(db) = env.d1("DB") else {
        return false;
    };
    db.prepare("SELECT id FROM ingest_multipart LIMIT 0")
        .run()
        .await
        .is_ok()
        && Publisher::open(env).await.is_ok()
}

/// The last canary's state for the bound credential: `passed`, `failed` or `missing` (none yet,
/// or one run with an earlier credential).
pub async fn canary_state(env: &Env) -> &'static str {
    let Ok(fingerprint) = env.var("INGEST_R2_PUBLISH_SHA256") else {
        return "missing";
    };
    let Ok(bucket) = env.bucket("DATA") else {
        return "missing";
    };
    let Ok(Some(object)) = bucket.get(CANARY_RESULT).execute().await else {
        return "missing";
    };
    let Some(Ok(text)) = (match object.body() {
        Some(body) => Some(body.text().await),
        None => None,
    }) else {
        return "missing";
    };
    let result: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    match (
        result["fingerprint"].as_str() == Some(fingerprint.to_string().as_str()),
        result["passed"].as_bool(),
    ) {
        (true, Some(true)) => "passed",
        (true, Some(false)) => "failed",
        _ => "missing",
    }
}

/// Multipart is ready for ingest: configured, and the canary passed for this credential.
pub async fn ready(env: &Env) -> bool {
    configured(env).await && canary_state(env).await == "passed"
}

/// One check of the canary, for its result.
fn check(checks: &mut Vec<serde_json::Value>, name: &str, ok: bool, detail: &str) -> bool {
    checks.push(json!({ "check": name, "ok": ok, "detail": detail }));
    ok
}

async fn state_of(response: Result<Response>) -> (u16, String) {
    match response {
        Ok(mut r) => {
            let status = r.status_code();
            let body: serde_json::Value = r.json().await.unwrap_or_default();
            (
                status,
                body["state"].as_str().unwrap_or_default().to_string(),
            )
        }
        Err(e) => (0, e.to_string()),
    }
}

/// The Data Worker's multipart canary (docs/plans/multipart-enable.md, "Canary"): a generated
/// [`CANARY_BYTES`] object through the real path (checkpoints, binding parts, the signed
/// create-only completion) at its own key under [`CANARY_PREFIX`], read back, then deleted.
/// Only that one object and its checkpoint row are removed. The result is kept at
/// [`CANARY_RESULT`] for readiness, and answered.
pub async fn canary(env: &Env) -> Result<serde_json::Value> {
    let fingerprint = env
        .var("INGEST_R2_PUBLISH_SHA256")
        .map(|v| v.to_string())
        .unwrap_or_default();
    let mut checks = Vec::new();
    let passed = run_canary(env, &mut checks).await;
    let result = json!({
        "fingerprint": fingerprint,
        "passed": passed,
        "bytes": CANARY_BYTES,
        "checks": checks,
        "at_ms": worker::js_sys::Date::now() as u64,
    });
    if !fingerprint.is_empty() {
        env.bucket("DATA")?
            .put(CANARY_RESULT, result.to_string())
            .execute()
            .await?;
    }
    Ok(result)
}

async fn run_canary(env: &Env, checks: &mut Vec<serde_json::Value>) -> bool {
    let publisher = match Publisher::open(env).await {
        Ok(p) => p,
        Err(e) => return check(checks, "publisher", false, &e.to_string()),
    };
    check(checks, "publisher", true, "the bound credential opens");
    let (Ok(db), Ok(bucket)) = (env.d1("DB"), env.bucket("DATA")) else {
        return check(checks, "bindings", false, "missing DB or DATA");
    };
    let Ok(nonce) = webauthn::random() else {
        return check(checks, "nonce", false, "no randomness");
    };
    let nonce = datastore::sha256_hex(nonce.as_bytes());
    let sha = canary_sha256(nonce.as_bytes());
    let Ok(write_id) = webauthn::random().map(|r| datastore::sha256_hex(r.as_bytes())) else {
        return check(checks, "nonce", false, "no randomness");
    };
    let Some(write) = Write::canary(&sha, write_id) else {
        return check(checks, "write", false, "invalid canary");
    };
    let key = write.key();
    let slot = datastore::sha256_hex(format!("canary\0{key}").as_bytes());
    let ok = canary_upload(
        &db,
        &bucket,
        &publisher,
        &slot,
        write,
        nonce.as_bytes(),
        checks,
    )
    .await
        && canary_create_only(&bucket, &publisher, &key, checks).await
        && canary_read_back(&bucket, &key, &sha, checks).await;
    // Remove only the canary object (never anything else) and its checkpoint row.
    let removed = is_canary_key(&key) && bucket.delete(&key).await.is_ok();
    let row = match db
        .prepare("DELETE FROM ingest_multipart WHERE id = ?1")
        .bind(&[crate::store::js(&json!(slot))])
    {
        Ok(statement) => statement.run().await.is_ok(),
        Err(_) => false,
    };
    let gone = matches!(bucket.head(&key).await, Ok(None));
    check(
        checks,
        "cleanup",
        removed && row && gone,
        "canary object and checkpoint removed",
    ) && ok
}

async fn canary_upload(
    db: &D1Database,
    bucket: &Bucket,
    publisher: &Publisher,
    slot: &str,
    write: Write,
    nonce: &[u8],
    checks: &mut Vec<serde_json::Value>,
) -> bool {
    let (status, state) =
        state_of(start(db, bucket, slot, Some(write), |_| async { Ok(true) }).await).await;
    if !check(
        checks,
        "start",
        status == 200 && state == "open",
        &format!("{status} {state}"),
    ) {
        return false;
    }
    let mut number = 1;
    while let Some(bytes) = canary_part(nonce, number) {
        let (status, state) = state_of(put_part(db, bucket, slot, number, bytes, None).await).await;
        if !check(
            checks,
            &format!("part {number}"),
            status == 200 && state == "confirmed",
            &format!("{status} {state}"),
        ) {
            return false;
        }
        number += 1;
    }
    let (status, state) = state_of(complete(db, bucket, publisher, slot).await).await;
    check(
        checks,
        "complete",
        status == 200 && state == "published",
        &format!("{status} {state}"),
    )
}

/// A second create-only completion on the same key must be refused (412) by R2 itself.
async fn canary_create_only(
    bucket: &Bucket,
    publisher: &Publisher,
    key: &str,
    checks: &mut Vec<serde_json::Value>,
) -> bool {
    let upload = match bucket.create_multipart_upload(key).execute().await {
        Ok(u) => u,
        Err(e) => return check(checks, "create-only", false, &e.to_string()),
    };
    let id = upload.upload_id().await;
    let part = match upload.upload_part(1, vec![0_u8; 1]).await {
        Ok(p) => p,
        Err(e) => {
            let _ = upload.abort().await;
            return check(checks, "create-only", false, &e.to_string());
        }
    };
    let etag = part.etag();
    let xml = format!(
        "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>\"{}\"</ETag></Part></CompleteMultipartUpload>",
        etag.trim_matches('"')
    );
    let answer = publisher.complete(key, &id, &xml).await;
    let _ = upload.abort().await;
    let (ok, detail) = match answer {
        Ok(answer) => (answer == Completion::PreconditionFailed, answer.detail()),
        Err(e) => (
            false,
            format!("no answer from R2: {}", transport_detail(&e)),
        ),
    };
    check(
        checks,
        "create-only",
        ok,
        &format!("a second completion answered {detail}"),
    )
}

async fn canary_read_back(
    bucket: &Bucket,
    key: &str,
    sha: &str,
    checks: &mut Vec<serde_json::Value>,
) -> bool {
    use futures_util::StreamExt;
    use sha2::Digest;
    let Ok(Some(object)) = bucket.get(key).execute().await else {
        return check(checks, "read back", false, "the canary is missing");
    };
    let size = object.size();
    let Some(Ok(mut stream)) = object.body().map(|b| b.stream()) else {
        return check(checks, "read back", false, "no body");
    };
    let mut digest = sha2::Sha256::new();
    let mut read = 0_u64;
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            return check(checks, "read back", false, "read failed");
        };
        read += chunk.len() as u64;
        digest.update(&chunk);
    }
    let got = format!("{:x}", digest.finalize());
    check(
        checks,
        "read back",
        size == CANARY_BYTES && read == CANARY_BYTES && got == sha,
        "size and SHA-256 match",
    )
}

/// Internal adapter for a historical message whose complete identity was verified during staging.
/// Route callers enter through the signed ingest grant instead.
pub(crate) struct MailUpload<'a> {
    db: D1Database,
    bucket: Bucket,
    slot: String,
    write: Write,
    env: &'a Env,
}

impl<'a> MailUpload<'a> {
    pub(crate) fn new(env: &'a Env, key: &str, size: u64, staging_id: &str) -> Result<Self> {
        let write_id = datastore::sha256_hex(format!("mail-stage:{staging_id}:{key}").as_bytes());
        let write = Write::new(key, size, write_id)
            .ok_or_else(|| fail("invalid historical mail multipart identity"))?;
        Ok(Self {
            db: env.d1("DB")?,
            bucket: env.bucket("DATA")?,
            slot: datastore::sha256_hex(format!("mail-multipart:{staging_id}:{key}").as_bytes()),
            write,
            env,
        })
    }

    pub(crate) async fn start(&self) -> Result<Started> {
        // Reuse the same publisher prerequisite as the signed ingest route so a transfer
        // never opens a multipart upload it cannot complete.
        Publisher::open(self.env).await?;
        multipart::start(
            &D1Slot {
                db: &self.db,
                bucket: &self.bucket,
                slot: &self.slot,
            },
            Write::new(
                &self.write.key(),
                self.write.size,
                self.write.write_id.clone(),
            )
            .ok_or_else(|| fail("invalid historical mail multipart identity"))?,
            worker::js_sys::Date::now() as u64,
            |_| async { Ok(true) },
        )
        .await
    }

    pub(crate) async fn part(&self, number: u32, bytes: Vec<u8>) -> Result<()> {
        let response = put_part(&self.db, &self.bucket, &self.slot, number, bytes, None).await?;
        if response.status_code() != 200 {
            return Err(fail("historical mail multipart part was refused"));
        }
        Ok(())
    }

    pub(crate) async fn complete(&self) -> Result<bool> {
        let publisher = Publisher::open(self.env).await?;
        match complete(&self.db, &self.bucket, &publisher, &self.slot)
            .await?
            .status_code()
        {
            200 => Ok(true),
            412 => Ok(false),
            _ => Err(fail("historical mail multipart publication is unresolved")),
        }
    }

    pub(crate) async fn release(&self) -> Result<()> {
        if let Some((_, Saved::Open { .. })) = load(&self.db, &self.slot).await? {
            let response = abort(&self.db, &self.bucket, &self.slot).await?;
            if response.status_code() != 200 {
                return Err(fail("historical mail multipart release is unresolved"));
            }
        }
        if let Some((raw, saved)) = load(&self.db, &self.slot).await?
            && matches!(
                saved,
                Saved::Closed { .. } | Saved::Published { .. } | Saved::Starting { .. }
            )
        {
            D1Slot {
                db: &self.db,
                bucket: &self.bucket,
                slot: &self.slot,
            }
            .remove(&raw)
            .await?;
        }
        Ok(())
    }
}

/// Called only by the managed destination after validating its signed, per-run grant.
pub async fn fetch<F, R>(
    request: &mut Request,
    env: &Env,
    run: &str,
    key: &str,
    operation: &str,
    reserve: F,
) -> Result<Response>
where
    F: FnOnce(u64) -> R,
    R: Future<Output = Result<bool>>,
{
    match handle(request, env, run, key, operation, reserve).await {
        Ok(response) => Ok(response),
        // A D1, R2 or runtime error: a 500 that says why, made safe (no upload ID, URL or
        // query), rather than the runtime's bare one (docs/plans/ingest-stall.md). The runner
        // waits it out and, if it persists, records the reason in the file's failure.
        Err(e) => {
            let why = pigeon_ingest::managed_destination::safe_detail(&e.to_string());
            worker::console_error!("ingest {operation} failed: {why}");
            Ok(Response::from_json(&json!({ "state": "error", "error": why }))?.with_status(500))
        }
    }
}

async fn handle<F, R>(
    request: &mut Request,
    env: &Env,
    run: &str,
    key: &str,
    operation: &str,
    reserve: F,
) -> Result<Response>
where
    F: FnOnce(u64) -> R,
    R: Future<Output = Result<bool>>,
{
    let Some(sha) = key.rsplit('/').next() else {
        return reply(400, "invalid blob key");
    };
    if Write::new(
        key,
        pigeon_ingest::immutable_multipart::PART_BYTES + 1,
        sha.into(),
    )
    .is_none()
    {
        return reply(400, "invalid blob key");
    }
    let publisher = if matches!(operation, "multipart-start" | "multipart-complete") {
        match Publisher::open(env).await {
            Ok(publisher) => Some(publisher),
            Err(_) => return reply(503, "immutable multipart publication is unavailable"),
        }
    } else {
        None
    };
    let slot = datastore::sha256_hex(format!("{run}\0{key}").as_bytes());
    let db = env.d1("DB")?;
    let bucket = env.bucket("DATA")?;
    match operation {
        "multipart-start" => {
            let size = request
                .headers()
                .get("x-ingest-size")?
                .and_then(|s| s.parse().ok())
                .unwrap_or_default();
            let write_id = datastore::sha256_hex(webauthn::random()?.as_bytes());
            let write = Write::new(key, size, write_id);
            start(&db, &bucket, &slot, write, reserve).await
        }
        "multipart-part" => part(request, &db, &bucket, &slot).await,
        "multipart-complete" => {
            let publisher = publisher.ok_or_else(|| fail("multipart publisher missing"))?;
            complete(&db, &bucket, &publisher, &slot).await
        }
        "multipart-abort" => abort(&db, &bucket, &slot).await,
        _ => reply(400, "unsupported multipart operation"),
    }
}
