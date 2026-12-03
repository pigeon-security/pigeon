//! A write-only historical mail import route with its own opt-in signing credential.

use futures_util::StreamExt;
use pigeon_ingest::{
    audit::{PipelineKind, PipelineTerminal, terminal_object},
    protocol,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use worker::{Conditional, Env, Method, Request, RequestInit, Response, Result, Storage};

use crate::{json_answer, mail, mail_large, now_ms, store};

pub const PATH: &str = "/data/mail-import";
pub const TERMINAL_PATH: &str = "/data/mail-import/terminal";
const AUDIT_LIMIT: usize = 4096;
const DIGEST_HEADER: &str = "x-pigeon-body-sha256";
const KEY: &str = "MAIL_IMPORT_KEY";
const METADATA_LIMIT: usize = 8192;
// Compatibility envelope for clients using the original, single-request protocol.
const BODY_LIMIT: usize = 25 * 1024 * 1024 + METADATA_LIMIT + 4;
const STAGED_LIMIT: usize = mail_large::CHUNK_BYTES as usize + METADATA_LIMIT + 4;
pub(crate) const STAGED_PATH: &str = "/data/mail-import/staged";
pub(crate) const STAGED_INTERNAL: &str = "/mail-import-staged";
const STAGED_KEY: &str = "local-mail-upload";
const EXPIRY_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    source: pigeon_email::Source,
    size: u64,
    sha256: String,
    offset: u64,
}

#[derive(Deserialize, Serialize)]
struct Upload {
    staged: mail_large::Staged,
    duplicate: Option<bool>,
    expires_ms: i64,
}

fn frame(body: &[u8]) -> Option<(Frame, &[u8])> {
    let length = u32::from_be_bytes(body.get(..4)?.try_into().ok()?) as usize;
    if length > METADATA_LIMIT {
        return None;
    }
    let metadata: Frame = serde_json::from_slice(body.get(4..4 + length)?).ok()?;
    let raw = body.get(4 + length..)?;
    if !matches!(metadata.source, pigeon_email::Source::Imap { .. })
        || metadata.sha256.len() != 64
        || !metadata
            .sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || metadata.size == 0
        || metadata.offset > metadata.size
        || (metadata.offset < metadata.size
            && (!metadata.offset.is_multiple_of(mail_large::CHUNK_BYTES)
                || raw.len() as u64
                    != (metadata.size - metadata.offset).min(mail_large::CHUNK_BYTES)))
        || (metadata.offset == metadata.size && !raw.is_empty())
    {
        return None;
    }
    Some((metadata, raw))
}

fn upload_id(frame: &Frame) -> Result<String> {
    // The source locates the sighting. Including it keeps different folder sightings independent.
    let fields = serde_json::to_vec(&(&frame.source, frame.size, &frame.sha256))
        .map_err(|_| crate::fail("invalid staged upload identity"))?;
    Ok(format!("{:x}", Sha256::digest(&fields)))
}

pub(crate) async fn staged_receive(req: &mut Request, env: &Env) -> Result<Response> {
    let body = match authenticated_body(req, env, STAGED_PATH, STAGED_LIMIT).await? {
        Verified::Body(body) => body,
        Verified::Rejected(response) => return Ok(response),
    };
    let Some((frame, _)) = frame(&body) else {
        return Response::error("invalid staged historical message", 400);
    };
    let Ok(namespace) = env.durable_object("INGEST_JOB") else {
        return Response::error("apply the Data plan with the ingest runtime", 409);
    };
    let stub = namespace
        .id_from_name(&format!("local-mail-{}", upload_id(&frame)?))?
        .get_stub()?;
    let mut init = RequestInit::new();
    init.with_method(Method::Post).with_body(Some(
        worker::js_sys::Uint8Array::from(body.as_slice()).into(),
    ));
    let internal = Request::new_with_init(&format!("https://ingest-job{STAGED_INTERNAL}"), &init)?;
    stub.fetch_with_request(internal).await
}

pub(crate) async fn staged_command(
    env: &Env,
    storage: Storage,
    req: &mut Request,
) -> Result<Response> {
    let body = req.bytes().await?;
    let Some((frame, raw)) = frame(&body) else {
        return Response::error("invalid staged historical message", 400);
    };
    let mut upload = match storage.get::<Upload>(STAGED_KEY).await? {
        Some(upload) if upload.expires_ms <= now_ms() => {
            storage
                .set_alarm(std::time::Duration::from_millis(1))
                .await?;
            return Response::error("upload checkpoint expired", 425);
        }
        Some(upload) => upload,
        None if frame.offset == 0 => {
            let Some(staged) = mail_large::Staged::new(upload_id(&frame)?, frame.size) else {
                return Response::error("message exceeds the immutable storage limit", 413);
            };
            Upload {
                staged,
                duplicate: None,
                expires_ms: 0,
            }
        }
        None => return Response::error("upload checkpoint expired", 425),
    };
    if let Some(duplicate) = upload.duplicate {
        return if frame.offset == frame.size {
            json_answer(200, json!({"id": frame.sha256, "duplicate": duplicate}))
        } else {
            json_answer(200, json!({"offset": frame.size}))
        };
    }
    if frame.offset > upload.staged.offset() {
        return Response::error("upload checkpoint expired", 425);
    }
    upload.expires_ms = now_ms() + EXPIRY_MS;
    storage.put(STAGED_KEY, &upload).await?;
    storage
        .set_alarm(std::time::Duration::from_millis(EXPIRY_MS as u64))
        .await?;
    if !raw.is_empty() {
        upload.staged.push(env, frame.offset, raw).await?;
        storage.put(STAGED_KEY, &upload).await?;
        return json_answer(200, json!({"offset": upload.staged.offset()}));
    }
    if upload.staged.content().as_ref().map(|c| c.sha256.as_str()) != Some(frame.sha256.as_str()) {
        return Response::error("staged message digest mismatch", 400);
    }
    let published = upload.staged.publish_step(env, false).await?;
    storage.put(STAGED_KEY, &upload).await?;
    if published.is_some() {
        let answer = upload.staged.finish(env, frame.source, false).await?;
        upload.duplicate = answer.map(|outcome| outcome.duplicate);
        storage.put(STAGED_KEY, &upload).await?;
        if let Some(duplicate) = upload.duplicate {
            storage
                .set_alarm(std::time::Duration::from_millis(1))
                .await?;
            return json_answer(200, json!({"id": frame.sha256, "duplicate": duplicate}));
        }
    }
    json_answer(202, json!({"offset": frame.size}))
}

pub(crate) async fn staged_alarm(env: &Env, storage: Storage) -> Result<bool> {
    let Some(mut upload) = storage.get::<Upload>(STAGED_KEY).await? else {
        return Ok(false);
    };
    if upload.duplicate.is_none() && now_ms() < upload.expires_ms {
        storage
            .set_alarm(std::time::Duration::from_millis(
                (upload.expires_ms - now_ms()).max(1) as u64,
            ))
            .await?;
    } else if upload.staged.cleanup_step(env).await? {
        if now_ms() >= upload.expires_ms {
            storage.delete(STAGED_KEY).await?;
        } else {
            storage.put(STAGED_KEY, &upload).await?;
            storage
                .set_alarm(std::time::Duration::from_millis(
                    (upload.expires_ms - now_ms()).max(1) as u64,
                ))
                .await?;
        }
    } else {
        storage.put(STAGED_KEY, &upload).await?;
        storage
            .set_alarm(std::time::Duration::from_millis(1000))
            .await?;
    }
    Ok(true)
}

fn missing() -> Result<Response> {
    Response::empty().map(|r| r.with_status(404))
}

enum Verified {
    Body(Vec<u8>),
    Rejected(Response),
}

async fn authenticated_body(
    req: &mut Request,
    env: &Env,
    path: &str,
    limit: usize,
) -> Result<Verified> {
    let (Ok(instance), Ok(approved)) = (env.var("INSTANCE"), env.var("MAIL_IMPORT_INSTANCE"))
    else {
        return Ok(Verified::Rejected(missing()?));
    };
    if instance.to_string() != approved.to_string() {
        return Ok(Verified::Rejected(missing()?));
    }
    let (Ok(key), Some(signature), Some(digest)) = (
        env.secret(KEY),
        req.headers().get(protocol::SIGNATURE_HEADER)?,
        req.headers().get(DIGEST_HEADER)?,
    ) else {
        return Ok(Verified::Rejected(missing()?));
    };
    let key = key.to_string();
    if key.trim().len() < 32
        || protocol::verify_digest(&signature, "POST", path, &digest, key.as_bytes(), now_ms())
            .is_err()
    {
        return Ok(Verified::Rejected(missing()?));
    }
    let mut hasher = Sha256::new();
    let mut body = Vec::new();
    let mut stream = req.stream()?;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if chunk.len() > limit - body.len() {
            return Ok(Verified::Rejected(json_answer(
                413,
                json!({ "error": "body exceeds import limit" }),
            )?));
        }
        hasher.update(&chunk);
        body.extend_from_slice(&chunk);
    }
    if format!("{:x}", hasher.finalize()) != digest {
        return Ok(Verified::Rejected(missing()?));
    }
    Ok(Verified::Body(body))
}

pub async fn receive(req: &mut Request, env: &Env) -> Result<Response> {
    let body = match authenticated_body(req, env, PATH, BODY_LIMIT).await? {
        Verified::Body(body) => body,
        Verified::Rejected(response) => return Ok(response),
    };
    let invalid = || json_answer(400, json!({ "error": "invalid historical message" }));
    let Some(length_bytes) = body.get(..4).and_then(|b| <[u8; 4]>::try_from(b).ok()) else {
        return invalid();
    };
    let length = u32::from_be_bytes(length_bytes) as usize;
    if length > METADATA_LIMIT {
        return invalid();
    }
    let Some(metadata) = body.get(4..4 + length) else {
        return invalid();
    };
    let Ok(source) = serde_json::from_slice(metadata) else {
        return invalid();
    };
    if !matches!(source, pigeon_email::Source::Imap { .. }) {
        return invalid();
    }
    let raw = &body[4 + length..];
    match mail::import(
        &store::Runtime::new(env),
        raw,
        source,
        &store::now_rfc3339(),
    )
    .await
    {
        Ok(imported) => json_answer(
            200,
            json!({ "id": imported.id, "duplicate": imported.duplicate }),
        ),
        Err(mail::NOT_STORED) => json_answer(503, json!({ "error": mail::NOT_STORED })),
        Err(mail::TOO_LARGE) => json_answer(413, json!({ "error": mail::TOO_LARGE })),
        Err(_) => invalid(),
    }
}

pub async fn terminal(req: &mut Request, env: &Env) -> Result<Response> {
    let body = match authenticated_body(req, env, TERMINAL_PATH, AUDIT_LIMIT).await? {
        Verified::Body(body) => body,
        Verified::Rejected(response) => return Ok(response),
    };
    let invalid = || json_answer(400, json!({ "error": "invalid terminal audit" }));
    let Ok(terminal) = serde_json::from_slice::<PipelineTerminal>(&body) else {
        return invalid();
    };
    // This route can only write redacted terminal records for its approved email import
    // capability. Local import invocations never start compute or have a provider bill.
    if terminal.run_id.len() != 32
        || !terminal.run_id.bytes().all(|b| b.is_ascii_hexdigit())
        || terminal.cleanup.is_some()
        || terminal.estimated_usd_micros.is_some()
    {
        return invalid();
    }
    let instance = env.var("MAIL_IMPORT_INSTANCE")?.to_string();
    let Some(object) = terminal_object(&instance, PipelineKind::EmailIngest, &terminal) else {
        return invalid();
    };
    let (label, bucket, key) = match env.bucket("JOBS_AUDIT") {
        Ok(audit) => ("stored", audit, object.key),
        Err(_) => (
            "pending",
            env.bucket("DATA")?,
            format!("mail-import/audit-outbox/{}", object.key),
        ),
    };
    // The key includes the complete record's content hash. Replays are idempotent and do not
    // change a prior record. An R2 failure is still visible to the client and can be replayed.
    bucket
        .put(&key, object.json)
        .only_if(Conditional {
            etag_does_not_match: Some("*".into()),
            ..Default::default()
        })
        .execute()
        .await?;
    json_answer(200, json!({ "run_id": terminal.run_id, "audit": label }))
}
