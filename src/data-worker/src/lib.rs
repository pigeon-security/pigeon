//! The instance's data Worker: for now, the ingest job runner for Backblaze B2 as a Cloudflare
//! Container and the manifest applier for the D1 dedupe index (docs/plans/ingest.md, decision
//! 13); and the lite tier of the unified data store (docs/plans/email.md): the `email` handler
//! ([`mail`], [`store`]), the signed read ops at `/data/call`, and the B2 backup consumer.
//!
//! Not a platform Worker: no landing deploys it; an instance plan uploads it.
//!
//! Its names come from its bindings alone: the instance plan names them after the store,
//! `{store}` (`data_store::store_name`: `{instance}-data`, `pigeon-data` on home, unless the
//! record names its own store). Bindings: `DATA_KEY` (secret), `DB` (D1 `{store}`), `DATA` (R2
//! `{store}`), `CATALOG` (D1 `{store}-catalog`), `INSTANCE` (text, the instance id), `BACKUP`
//! (text, the B2 bucket), `B2_KEYS` (Secrets Store, the store's B2 key slot,
//! `data_store::b2_slot`), `JOBS_AUDIT` (the approved private Jobs bucket for a linked backup),
//! `INGEST_JOB` (the Durable Object, ingest only). It consumes the backup queue, `{store}-backup`.

mod archive_delete;
mod browse;
mod browse_backfill;
mod browse_file;
mod browse_projection;
mod browse_run;
mod catalog_cleanup;
mod dehydrate;
mod digitalocean_compute;
mod export;
mod immutable_multipart;
mod ingest_job;
pub mod mail;
mod mail_backfill;
mod mail_backfill_imap;
mod mail_backfill_manifest;
mod mail_backfill_store;
mod mail_import;
mod mail_large;
mod mail_large_mime;
mod mail_reparse;
mod managed_dest;
mod scaleway_compute;
mod source_credentials;
pub mod store;

pub use ingest_job::IngestJob;
pub use pigeon_ingest;

use pigeon_ingest::container_job::{self, Start};
use pigeon_ingest::index;
use pigeon_ingest::manifest::ManifestLine;
use pigeon_ingest::protocol::{self, StopRequest};
use serde_json::{Value, json};
use worker::wasm_bindgen::JsValue;
use worker::{
    Context, D1PreparedStatement, Env, ForwardableEmailMessage, MessageBatch, MessageExt, Method,
    Request, RequestInit, Response, Result, console_log, event,
};

fn now_ms() -> i64 {
    worker::Date::now().as_millis() as i64
}

fn json_answer(status: u16, body: Value) -> Result<Response> {
    Ok(Response::from_json(&body)?.with_status(status))
}

fn fail(reason: impl Into<String>) -> worker::Error {
    worker::Error::RustError(reason.into())
}

/// Verifies a signed request and answers its body, or the 401 to send back.
async fn signed_body(
    req: &mut Request,
    env: &Env,
) -> Result<std::result::Result<Vec<u8>, Response>> {
    let header = req.headers().get(protocol::SIGNATURE_HEADER)?;
    let path = req.path();
    let body = req.bytes().await?;
    let key = env.secret("DATA_KEY")?.to_string();
    let ok = match header {
        Some(h) => protocol::verify(&h, "POST", &path, &body, key.as_bytes(), now_ms()).is_ok(),
        None => false,
    };
    if ok {
        Ok(Ok(body))
    } else {
        Ok(Err(json_answer(401, json!({ "error": "unauthorized" }))?))
    }
}

/// Sends `body` to the `IngestJob` object named `run`, at `path`.
async fn to_job(env: &Env, run: &str, path: &str, body: Vec<u8>) -> Result<Response> {
    let text = String::from_utf8(body).map_err(|_| fail("body is not text"))?;
    let stub = env
        .durable_object("INGEST_JOB")?
        .id_from_name(run)?
        .get_stub()?;
    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_body(Some(JsValue::from_str(&text)));
    let req = Request::new_with_init(&format!("https://ingest-job{path}"), &init)?;
    stub.fetch_with_request(req).await
}

/// The HTTP surface: signed `POST /ingest/start` and `/ingest/stop`, open `GET /ingest/health`,
/// and the data store's signed `POST /data/call`, which answers 404 with no body unless signed.
///
/// While the store is frozen for dehydration (docs/plans/data-dehydrate.md) every write route
/// answers 409 and reads keep working; once it is dehydrated (no `DATA` binding) a write
/// answers 410, and a read that needed the bucket answers 410 "dehydrated: restore from B2".
#[event(fetch)]
async fn fetch(req: Request, env: Env, ctx: Context) -> Result<Response> {
    use pigeon_ingest::dehydrate::{self as dh, Binding};
    let path = req.path();
    match dehydrate::binding(&env) {
        Some(Binding::Frozen) if dh::refuses_while_frozen(&path) => {
            json_answer(409, json!({ "error": dh::FROZEN }))
        }
        Some(Binding::Dehydrated) if dh::refuses_while_frozen(&path) => {
            json_answer(410, json!({ "error": dh::DEHYDRATED }))
        }
        Some(Binding::Dehydrated) => match route(req, &env, ctx).await {
            Ok(response) => Ok(response),
            Err(err) => {
                console_log!("a request of a dehydrated store failed: {err}");
                json_answer(410, json!({ "error": dh::DEHYDRATED }))
            }
        },
        _ => route(req, &env, ctx).await,
    }
}

async fn route(mut req: Request, env: &Env, _ctx: Context) -> Result<Response> {
    let env = env.clone();
    let path = req.path();
    match (req.method(), path.as_str()) {
        (Method::Post, pigeon_ingest::browse_call::PATH) => browse::fetch(&env, &mut req).await,
        (Method::Post, pigeon_ingest::archive_delete::PATH) => {
            archive_delete::fetch(&env, &mut req).await
        }
        (Method::Post, pigeon_ingest::browse_run::BACKFILL_PATH) => {
            browse::start_backfill(&env, &mut req).await
        }
        (Method::Post, pigeon_ingest::catalog_cleanup::PATH) => {
            catalog_cleanup::fetch(&env, &mut req).await
        }
        (Method::Post, pigeon_ingest::datastore::CALL_PATH) => {
            let body = match signed_body(&mut req, &env).await? {
                Ok(b) => b,
                Err(_) => return Response::empty().map(|r| r.with_status(404)),
            };
            store::call(&env, &body).await
        }
        (Method::Post, pigeon_ingest::mail_backfill::PATH) => {
            mail_backfill::control(&env, &mut req).await
        }
        (Method::Post, mail_import::STAGED_PATH) => {
            mail_import::staged_receive(&mut req, &env).await
        }
        (Method::Post, mail_import::PATH) => mail_import::receive(&mut req, &env).await,
        (Method::Post, mail_import::TERMINAL_PATH) => mail_import::terminal(&mut req, &env).await,
        (Method::Post, pigeon_cloud::digitalocean_compute::PATH) => {
            digitalocean_compute::fetch(&mut req, &env).await
        }
        (Method::Get, "/ingest/health") => json_answer(200, json!({ "ok": true })),
        (Method::Post, pigeon_ingest::scaleway::BROKER_PATH) => {
            scaleway_compute::fetch(&mut req, &env).await
        }
        (Method::Post, pigeon_ingest::source_credentials::RUN_PATH) => {
            source_credentials::runner_read(&mut req, &env).await
        }
        (Method::Post, pigeon_ingest::source_credentials::READY_PATH) => {
            source_credentials::verify(&mut req, &env).await
        }
        (Method::Post, pigeon_ingest::source_credentials::HEAD_SAMPLE_PATH) => {
            source_credentials::head_sample(&mut req, &env).await
        }
        (Method::Post, pigeon_ingest::managed_destination::PATH) => {
            managed_dest::fetch(&mut req, &env).await
        }
        (Method::Post, pigeon_ingest::managed_destination::READY_PATH) => {
            managed_dest::ready(&mut req, &env).await
        }
        (Method::Post, pigeon_ingest::managed_destination::CANARY_PATH) => {
            managed_dest::canary(&mut req, &env).await
        }
        (Method::Post, protocol::START_PATH) => {
            let body = match signed_body(&mut req, &env).await? {
                Ok(b) => b,
                Err(denied) => return Ok(denied),
            };
            let Ok(start) = serde_json::from_slice::<Start>(&body) else {
                return json_answer(400, json!({ "error": "not a start request" }));
            };
            let job = &start.request.job;
            if !container_job::valid_run(&job.run) {
                return json_answer(400, json!({ "error": "invalid run id" }));
            }
            if start.image_revision.is_some() && job.instance != env.var("INSTANCE")?.to_string() {
                return json_answer(403, json!({ "error": "run belongs to another instance" }));
            }
            to_job(&env, &job.run, "/start", body).await
        }
        (Method::Post, container_job::READY_PATH) => {
            let body = match signed_body(&mut req, &env).await? {
                Ok(b) => b,
                Err(denied) => return Ok(denied),
            };
            to_job(&env, "readiness", "/ready", body).await
        }
        (Method::Post, path @ (protocol::STOP_PATH | container_job::STATUS_PATH)) => {
            let body = match signed_body(&mut req, &env).await? {
                Ok(b) => b,
                Err(denied) => return Ok(denied),
            };
            let Ok(stop) = serde_json::from_slice::<StopRequest>(&body) else {
                return json_answer(400, json!({ "error": "not a stop request" }));
            };
            if !container_job::valid_run(&stop.run) {
                return json_answer(400, json!({ "error": "invalid run id" }));
            }
            let op = if path == protocol::STOP_PATH {
                "/stop"
            } else {
                "/status"
            };
            to_job(&env, &stop.run, op, body).await
        }
        _ => json_answer(404, json!({ "error": "not found" })),
    }
}

use store::js;

/// Email Routing's handler (docs/plans/email.md): the catch-all rule sends every message here.
///
/// While the store is frozen or dehydrated (docs/plans/data-dehydrate.md, the owner's decision
/// 4) mail is answered with a temporary failure: the handler fails before reading the message,
/// so Email Routing answers the sender with a 4xx and the sender retries; nothing bounces.
#[event(email)]
async fn email(message: ForwardableEmailMessage, env: Env, _ctx: Context) -> Result<()> {
    use pigeon_ingest::dehydrate::{MailAnswer, mail_answer};
    if let MailAnswer::TemporaryFailure(why) = mail_answer(dehydrate::binding(&env)) {
        console_log!("mail answered with a temporary failure: the store is frozen");
        return Err(fail(why));
    }
    store::email(message, &env).await
}

/// Parses manifest JSONL; answers the good lines and how many were bad. Bad lines are logged
/// by number, never by content.
pub fn parse_lines(text: &str) -> (Vec<ManifestLine>, usize) {
    let mut lines = Vec::new();
    let mut bad = 0;
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<ManifestLine>(line) {
            Ok(l) => lines.push(l),
            Err(_) => {
                bad += 1;
                console_log!("manifest line {} skipped", n + 1);
            }
        }
    }
    (lines, bad)
}

/// Whether the D1 holds the dedupe index: migration `0007_ingest_index` is applied
/// (docs/plans/ingest-index-dry-run.md). Before it nothing is indexed and `head-many` asks R2.
pub(crate) async fn index_ready(env: &Env) -> bool {
    // No `migrations` table (an older or standalone database), or a failed read, is the same as
    // not applied: nothing is indexed, and `head-many` asks R2 for every key.
    store::rows(env, &pigeon_ingest::datastore::index_ready_query())
        .await
        .is_ok_and(|rows| !rows.is_empty())
}

/// Applies one manifest part to D1 as one batch, from the queue: the dry-run flag is read from
/// the run's `job.json`, which core writes and the runner may not. A part whose job cannot be
/// read is not applied (a dry run's lines must never be indexed as stored blobs).
async fn apply(env: &Env, key: &str) -> Result<()> {
    if !index_ready(env).await {
        return Ok(());
    }
    let bucket = env.bucket("DATA")?;
    let run = key
        .strip_prefix("ingest/runs/")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("");
    let job = match bucket
        .get(pigeon_ingest::manifest::job_key(run))
        .execute()
        .await?
    {
        Some(object) => match object.body() {
            Some(body) => {
                serde_json::from_str::<pigeon_ingest::manifest::JobIdentity>(&body.text().await?)
                    .ok()
            }
            None => None,
        },
        None => None,
    };
    let instance = env.var("INSTANCE")?.to_string();
    let Some(job) = job.filter(|job| job.run == run && job.instance == instance) else {
        console_log!("manifest part skipped: unreadable job");
        return Ok(());
    };
    let Some(object) = bucket.get(key).execute().await? else {
        // Gone: nothing to apply, and a retry would not bring it back.
        console_log!("manifest part is no longer available");
        return Ok(());
    };
    let Some(body) = object.body() else {
        return Ok(());
    };
    index_part(env, key, &body.text().await?, job.dry_run).await
}

/// Indexes manifest part `key` with body `text`; `dry_run` comes from the run's signed grant or
/// its core-written job, never from the lines.
pub(crate) async fn index_part(env: &Env, key: &str, text: &str, dry_run: bool) -> Result<()> {
    let (lines, bad) = parse_lines(text);
    if bad > 0 {
        console_log!("manifest part: {bad} invalid lines skipped");
    }
    let db = env.d1("DB")?;
    let mut prepared: Vec<D1PreparedStatement> = Vec::new();
    let mut statements = index::apply_part(key, &lines, dry_run, now_ms());
    // Archive deletions (docs/plans/data-delete-archives.md): a blob being deleted, or deleted
    // after this part's line of it was decided, is never indexed again by it.
    let deletions = archive_delete::ready(env).await?;
    if deletions && !dry_run {
        statements.push(pigeon_ingest::archive_delete::fence());
    }
    for s in statements {
        let params: Vec<JsValue> = s.params.iter().map(js).collect();
        prepared.push(db.prepare(&s.sql).bind(&params)?);
    }
    for result in db.batch(prepared).await? {
        if let Some(e) = result.error() {
            return Err(fail(format!("D1: {e}")));
        }
    }
    // Each projection can advance independently after the main DB commits. The queue
    // retries transient failures from the immutable manifest.
    let browse = browse_projection::live_part(env, key, &lines, dry_run, bad).await;
    let history = browse_run::live_part(env, key, text, dry_run).await;
    let archive = if deletions && !dry_run {
        archive_delete::live_part(env, key, &lines, bad).await
    } else {
        Ok(())
    };
    browse.and(history).and(archive)
}

mod backup;

/// The queue consumer: each message is an R2 event notification. On the backup queue
/// (`…-backup`) each new object is copied to B2, deletes never mirrored; otherwise a manifest
/// part is applied to the index and any other key is acknowledged and ignored. A D1, R2 or B2
/// error retries the message. The B2 destination is verified once per batch, by the first
/// message that copies, and reused by the rest.
#[event(queue)]
async fn queue(batch: MessageBatch<Value>, env: Env, _ctx: Context) -> Result<()> {
    if batch.queue().ends_with("-backup") {
        let mut target = backup::Batch::default();
        // A batch's export steps run side by side once the rest is done: copy lanes that come
        // in one batch then copy at once (docs/plans/data-export.md).
        let mut exports = Vec::new();
        // An export without a backup runs on this queue too, and a store whose backup was
        // removed keeps its bucket notification (pigeon never removes one): with no `BACKUP`
        // bound, backup work (new objects, inventory, copies, multipart) is acknowledged and
        // dropped.
        let backup_bound = env.var("BACKUP").is_ok();
        for message in batch.messages()? {
            use pigeon_ingest::backup_inventory::Message;
            let final_attempt = message.attempts() > pigeon_ingest::datastore::BACKUP_MAX_RETRIES;
            let started_ms = message.timestamp().as_millis();
            let body = message.body();
            let (key, etag) = if body.get("pigeon_backup").is_some() {
                let Ok(item) = serde_json::from_value::<Message>(body.clone()) else {
                    message.ack();
                    continue;
                };
                if !env
                    .var("BACKUP_GENERATION")
                    .is_ok_and(|v| v.to_string() == item.generation())
                {
                    message.ack();
                    continue;
                }
                if !backup_bound
                    && matches!(
                        item,
                        Message::Inventory { .. }
                            | Message::Copy { .. }
                            | Message::Multipart { .. }
                    )
                {
                    message.ack();
                    continue;
                }
                match item {
                    Message::Inventory { generation, cursor } => {
                        match backup::scan(&env, &generation, cursor).await {
                            Ok(()) => message.ack(),
                            Err(err) => {
                                console_log!("listing a backup inventory page failed: {err}");
                                if message.attempts() > pigeon_ingest::datastore::BACKUP_MAX_RETRIES
                                {
                                    let result = Err(backup::Failure::from(err));
                                    let _ = backup::audit(
                                        &env,
                                        &message.id(),
                                        message.timestamp().as_millis(),
                                        &result,
                                    )
                                    .await;
                                }
                                message.retry();
                            }
                        }
                        continue;
                    }
                    Message::Copy { key, etag, .. } => (key, Some(etag)),
                    Message::Export { export, step, .. } => {
                        exports.push((message, export, step, final_attempt));
                        continue;
                    }
                    Message::Verify {
                        generation,
                        run,
                        page,
                        cursor,
                        frozen_since_ms,
                        min_retention_days,
                        totals,
                        bucket_checks,
                    } => {
                        let page = dehydrate::Page {
                            generation,
                            run,
                            page,
                            cursor,
                            frozen_since_ms,
                            min_retention_days,
                            totals,
                            bucket_checks,
                            hashed: Vec::new(),
                        };
                        match dehydrate::verify(&env, page).await {
                            Ok(()) => message.ack(),
                            Err(err) => {
                                console_log!("a dehydrate verify page failed: {err}");
                                message.retry();
                            }
                        }
                        continue;
                    }
                    Message::VerifyLarge {
                        generation,
                        run,
                        page,
                        cursor,
                        frozen_since_ms,
                        min_retention_days,
                        totals,
                        bucket_checks,
                        hashing,
                    } => {
                        let page = dehydrate::Page {
                            generation,
                            run,
                            page,
                            cursor,
                            frozen_since_ms,
                            min_retention_days,
                            totals,
                            bucket_checks,
                            hashed: Vec::new(),
                        };
                        match dehydrate::verify_large(&env, page, hashing, final_attempt).await {
                            Ok(()) => message.ack(),
                            Err(err) => {
                                console_log!("a dehydrate large-object hash failed: {err}");
                                message.retry();
                            }
                        }
                        continue;
                    }
                    Message::Multipart { generation, id } => {
                        match backup::resume(
                            &env,
                            &mut target,
                            &generation,
                            &id,
                            &message.id(),
                            final_attempt,
                        )
                        .await
                        {
                            Ok(()) => message.ack(),
                            Err(err) => {
                                console_log!("backup checkpoint failed: {err}");
                                message.retry();
                            }
                        }
                        continue;
                    }
                }
            } else {
                let Some(event) = protocol::parse_event(body).filter(|_| backup_bound) else {
                    // A delete, not an event, or no backup bound: nothing to copy.
                    message.ack();
                    continue;
                };
                (event.key, None)
            };
            let result = backup::copy(&env, &mut target, &key, etag.as_deref(), started_ms).await;
            if result
                .as_ref()
                .is_ok_and(|result| result.as_ref().is_some_and(|copy| copy.scheduled))
            {
                message.ack();
                continue;
            }
            if (result.is_ok() || final_attempt)
                && backup::audit(
                    &env,
                    &message.id(),
                    message.timestamp().as_millis(),
                    &result,
                )
                .await
                .is_err()
            {
                console_log!("could not store a backup terminal Jobs receipt");
                message.retry();
                continue;
            }
            match result {
                Ok(_) => message.ack(),
                Err(err) => {
                    console_log!("backup of an object failed: {err}");
                    message.retry();
                }
            }
        }
        use futures_util::StreamExt;
        let env = &env;
        futures_util::stream::iter(exports)
            .for_each_concurrent(
                pigeon_ingest::export::BATCH_CONCURRENCY,
                |(message, export, step, final_attempt)| async move {
                    match export::step(env, &export, step, final_attempt).await {
                        Ok(()) => message.ack(),
                        Err(err) => {
                            console_log!("a Data export step failed: {err}");
                            let delay =
                                pigeon_ingest::export::retry_delay_seconds(message.attempts());
                            message.retry_with_options(
                                &worker::QueueRetryOptionsBuilder::new()
                                    .with_delay_seconds(delay)
                                    .build(),
                            );
                        }
                    }
                },
            )
            .await;
        return Ok(());
    }
    for message in batch.messages()? {
        match protocol::parse_event(message.body()) {
            Some(e) if e.is_manifest_part => match apply(&env, &e.key).await {
                Ok(()) => message.ack(),
                Err(error) => {
                    console_log!("applying manifest part failed: {error}");
                    message.retry();
                }
            },
            _ => message.ack(),
        }
    }
    Ok(())
}

// Rebuilt on 2026-11-27: its first artifact build waited on the proxy redeploy after incident 24.
// Built again on 2026-11-27: the proxy now serves the artifact lane through an R2 binding.
