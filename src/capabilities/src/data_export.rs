//! `data_export_start` and `data_export_status` (docs/plans/data-export.md): starting the
//! approved Data export and following it. The export itself runs in the Data Worker
//! (`src/data-worker/src/export.rs`), one bounded step per delivery on the backup queue, under
//! the `EXPORT` binding an approved plan uploaded; these tools queue its first step and read
//! its progress and report from the Jobs audit. Neither names a file.
//!
//! Starting needs no passkey of its own: what runs, and where, is what the person approved
//! with their passkey (the record's `data.export`, then the plan binding it). A step of any
//! other generation is dropped by the Worker.

use pigeon_core::mcp::Tool;
use pigeon_ingest::backup_inventory::Message;
use pigeon_ingest::datastore;
use pigeon_ingest::export::{self, Progress, Report, Step};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Error, Method, Result};

use crate::Context;
use crate::data_dehydrate::{account, read_json};
use crate::instances::record::Instance;
use crate::users::directory;

pub(crate) const START: &str = "data_export_start";
pub(crate) const STATUS: &str = "data_export_status";

/// How long a started export is remembered.
const RUN_KEPT_MS: i64 = 90 * 24 * 3_600_000;
/// A started export not finished within this long may be started again with `restart`.
pub const STALE_MS: u64 = 24 * 3_600_000;

fn bad(why: impl Into<String>) -> Error {
    Error::RustError(why.into())
}

pub fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: START,
            description: "Start the approved Data export (docs/plans/data-export.md): a \
                one-off copy of the store into the B2 bucket named by data.export, as real \
                files grouped by type (pdf/, jpg/, docx/ …), zips unpacked, mail as \
                eml/YYYY-MM-DD-<uuid>.eml, with INDEX.csv, INDEX.jsonl and SHA256SUMS at the \
                root. A dry_run export names every file and reports, copying nothing. Refused \
                unless the record names data.export and an approved plan has bound it (the \
                Worker drops any other generation). Refused while the same export is running, \
                unless restart is true and it has not moved for a day. With resume, a copy, \
                retry or index wait stalled for two hours (data_export_status says so) is \
                queued again where it stands: each open lane at its cursor, or the index, \
                copying nothing twice. \
                With retry, a finished run copies again only its files not copied (failed, \
                missing, or left uncopied when B2 was busy), with no naming, then writes the \
                index and the report again: no new round, plan or approval. Refused while the \
                store holds a file the export has not named. With requeue, a large upload that \
                has not moved for 20 minutes is queued again from its first part (its earlier \
                one stops itself), while the export copies, retries or waits on its index. \
                Follow it with data_export_status.",
            input_schema: json!({
                "type": "object", "additionalProperties": false,
                "properties": {
                    "instance": {"type": "string"},
                    "restart": {"type": "boolean",
                        "description": "Start again an export that stalled (no progress for a day)."},
                    "resume": {"type": "boolean",
                        "description": "Queue again a copy, retry or index wait stalled for two hours, where it stands."},
                    "retry": {"type": "boolean",
                        "description": "Copy again only a finished run's files not copied, then rewrite its index and report."},
                    "requeue": {"type": "boolean",
                        "description": "Queue again each large upload that has not moved for 20 minutes, from its first part."}
                },
                "required": ["instance"]
            }),
        },
        Tool {
            name: STATUS,
            description: "Read the Data export (docs/plans/data-export.md): the approved \
                bucket, mode and generation, the run's phase (naming, copying, indexing, \
                finished) and, once finished, its report: objects and bytes, by origin (file, \
                member, zip_whole, mail, unpacked), by state (named, copied, missing, failed), \
                the largest type folders, names changed, extensions added, index rows and \
                failures by reason. A copy with no progress for two hours lists its open \
                lanes (lane and position, never a file). While large uploads run (at most \
                4 at once), lists each (its sequence number, type folder, size, parts up, waits \
                for B2, times queued again and minutes since it last moved). Never names a \
                file.",
            input_schema: json!({
                "type": "object", "additionalProperties": false,
                "properties": { "instance": {"type": "string"} },
                "required": ["instance"]
            }),
        },
    ]
}

/// A started export, kept in the Directory.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub generation: String,
    pub mode: String,
    pub started_ms: u64,
}

/// The Directory key of an instance's started export.
pub fn run_key(instance: &str) -> String {
    format!("export_run:{instance}")
}

/// Why `data_export_start` may not start `record`'s export now, if it may not: no approved
/// export, or (without `restart`) the same export started and not finished, or (with it) one
/// that moved within [`STALE_MS`].
pub fn start_refusal(
    record: &Instance,
    run: Option<&Run>,
    progress: Option<&Progress>,
    restart: bool,
    now_ms: u64,
) -> Option<String> {
    let Some(binding) = crate::data_store::export_binding(record) else {
        return Some(
            "The record names no Data export: propose data.export {bucket, endpoint, region, \
             mode} with instance_propose and approve it with the passkey, set its key \
             (data-export-key-set), then plan and apply."
                .into(),
        );
    };
    if let Some(why) = crate::data_store::own_field_problems(record)
        .into_iter()
        .find(|(field, _)| *field == "export")
        .map(|(_, why)| why)
    {
        return Some(why);
    }
    let run = run.filter(|r| r.generation == binding.generation)?;
    let progress = progress.filter(|p| p.generation == run.generation);
    if progress.is_some_and(|p| p.phase == "finished") {
        return None;
    }
    let moved = progress.map_or(run.started_ms, |p| p.updated_ms.max(run.started_ms));
    if !restart {
        return Some(format!(
            "This export (generation {}) was started and has not finished: follow it with \
             data_export_status. If it has stalled for a day, start it with restart: true.",
            run.generation
        ));
    }
    (now_ms.saturating_sub(moved) < STALE_MS).then(|| {
        "This export moved within the last day: it is still running, so it is not restarted."
            .to_string()
    })
}

/// The first step's message: naming from the start, under the backup queue's `generation`
/// (`data_plan::queue_generation_at`) and the export's own.
pub fn first_step(generation: &str, export: &str) -> Message {
    Message::Export {
        generation: generation.into(),
        export: export.into(),
        step: Step::Name {
            mail: false,
            after_ms: 0,
            after: String::new(),
            page: 0,
        },
    }
}

/// Whether `progress` is a copy, a retry or an index wait ([`export::RESUMABLE`]) that has not
/// moved for [`export::STALLED_MS`]: each writes progress at every step, so nothing of it is
/// queued any more.
pub fn stalled(progress: Option<&Progress>, now_ms: u64) -> bool {
    progress.is_some_and(|p| {
        export::RESUMABLE.contains(&p.phase.as_str())
            && now_ms.saturating_sub(p.updated_ms) >= export::STALLED_MS
    })
}

/// Why `data_export_start` with `resume` may not queue `record`'s open lanes now, if it may
/// not: the current export must have been started and be copying, stalled
/// ([`stalled`]).
pub fn resume_refusal(
    record: &Instance,
    run: Option<&Run>,
    progress: Option<&Progress>,
    now_ms: u64,
) -> Option<String> {
    let Some(binding) = crate::data_store::export_binding(record) else {
        return Some("The record names no Data export.".into());
    };
    if run.is_none_or(|r| r.generation != binding.generation) {
        return Some("This export was not started: start it with data_export_start.".into());
    }
    let progress = progress.filter(|p| p.generation == binding.generation);
    if progress.is_none_or(|p| !export::RESUMABLE.contains(&p.phase.as_str())) {
        return Some(
            "Only a copy, a retry or an index wait can be resumed, and this export is in none \
             of them."
                .into(),
        );
    }
    (!stalled(progress, now_ms)).then(|| {
        "This export moved within the last two hours: it is still running, so nothing is \
         queued again."
            .to_string()
    })
}

/// Why `data_export_start` with `retry` may not retry `record`'s export now, if it may not:
/// the current export must be a run, started and finished. (Whether the store holds files it
/// has not named is checked in the store itself, [`unnamed_refusal`].) A record that still
/// receives or imports mail is refused too: its new messages would not be named.
pub fn retry_refusal(
    record: &Instance,
    run: Option<&Run>,
    progress: Option<&Progress>,
) -> Option<String> {
    let Some(binding) = crate::data_store::export_binding(record) else {
        return Some("The record names no Data export.".into());
    };
    if binding.mode != export::Mode::Run {
        return Some("A dry run copies nothing, so it has nothing to retry.".into());
    }
    if run.is_none_or(|r| r.generation != binding.generation) {
        return Some("This export was not started: start it with data_export_start.".into());
    }
    if [crate::data_store::MAIL_IMPORT, "data-email"]
        .iter()
        .any(|c| record.capabilities.contains_key(*c))
    {
        return Some(
            "This store still receives or imports mail, so a retry could leave new messages \
             out: propose data.export.round + 1, plan, apply and start."
                .into(),
        );
    }
    let progress = progress.filter(|p| p.generation == binding.generation);
    match progress {
        Some(p) if p.phase == "finished" => None,
        Some(p) if p.phase == "retrying" => {
            Some("This export is already retrying: follow it with data_export_status.".into())
        }
        _ => Some(
            "Only a finished export can be retried, and this one has not finished: follow it \
             with data_export_status."
                .into(),
        ),
    }
}

/// Why a retry is refused when the store holds `blobs` stored files and the run's last
/// `report` named fewer ([`export::named_blobs`]).
pub fn unnamed_refusal(blobs: i64, report: &Report) -> Option<String> {
    let unnamed = blobs - export::named_blobs(report);
    (unnamed > 0).then(|| {
        format!(
            "The store holds {unnamed} file(s) this export has not named, so a retry would \
             leave them out: propose data.export.round + 1, plan, apply and start, which names \
             them and keeps every other name."
        )
    })
}

/// Why `data_export_start` with `requeue` may not queue `record`'s large uploads again now, if
/// it may not: the current export must be started and copying, retrying or waiting on its
/// index ([`export::RESUMABLE`]), the phases a large upload runs in.
pub fn requeue_refusal(
    record: &Instance,
    run: Option<&Run>,
    progress: Option<&Progress>,
) -> Option<String> {
    let Some(binding) = crate::data_store::export_binding(record) else {
        return Some("The record names no Data export.".into());
    };
    if run.is_none_or(|r| r.generation != binding.generation) {
        return Some("This export was not started: start it with data_export_start.".into());
    }
    let progress = progress.filter(|p| p.generation == binding.generation);
    progress
        .is_none_or(|p| !export::RESUMABLE.contains(&p.phase.as_str()))
        .then(|| {
            "Large uploads run only while the export copies, retries or waits on its index, \
             and this export is doing none of them."
                .into()
        })
}

/// The large uploads still queued, from rows of [`export::SELECT_QUEUED`] at `now_ms`: each
/// one's sequence number, type folder, size, parts, waits and quiet minutes. Never its path.
pub fn large_uploads(rows: &[Value], now_ms: i64) -> Vec<Value> {
    rows.iter()
        .map(|r| {
            let size = r["size"].as_f64().unwrap_or(0.0) as u64;
            let touched = r["touched_ms"].as_f64().map(|t| t as i64);
            json!({
                "seq": r["seq"].as_f64().map(|n| n as i64),
                "folder": r["folder"],
                "bytes": size,
                "parts": size.div_ceil(export::PART_BYTES),
                "parts_up": r["parts"].as_f64().map(|n| n as i64),
                "b2_waits": r["deferrals"].as_f64().map(|n| n as i64),
                "requeued": r["requeues"].as_f64().map_or(0, |n| n as i64),
                "quiet_minutes": touched.map(|t| (now_ms - t).max(0) / 60_000),
                "quiet": export::requeue_wanted(touched, now_ms),
            })
        })
        .collect()
}

/// The note on `uploads` ([`large_uploads`]) that have gone quiet, if any.
pub fn quiet_note(uploads: &[Value]) -> Option<String> {
    let quiet = uploads.iter().filter(|u| u["quiet"] == true).count();
    (quiet > 0).then(|| {
        format!(
            "{quiet} of the large uploads have not moved for 20 minutes or more (or were \
             queued before uploads were tracked). The index wait queues each again once it \
             has been quiet for 45 minutes; data_export_start with requeue: true does it now."
        )
    })
}

/// A retry's first message, under the backup queue's `generation` and the export's own.
pub fn retry_message(generation: &str, export: &str) -> Message {
    Message::Export {
        generation: generation.into(),
        export: export.into(),
        step: Step::Retry {
            after_seq: 0,
            page: 0,
        },
    }
}

/// The messages that pick up a stalled run in `phase` with `open` lanes
/// ([`export::resume_plan`]), under the backup queue's `generation` and the export's own.
pub fn resume_messages(
    generation: &str,
    export: &str,
    phase: &str,
    open: &[(u32, i64)],
) -> Vec<Message> {
    export::resume_plan(phase, open)
        .into_iter()
        .map(|step| Message::Export {
            generation: generation.into(),
            export: export.into(),
            step,
        })
        .collect()
}

/// The note for a stalled copy with `open` lanes.
pub fn stalled_note(open: usize) -> String {
    format!(
        "Stalled: {open} copy lane(s) are open and nothing has moved for two hours or more, so \
         their steps are no longer queued (most likely in the backup queue's dead-letter \
         queue). data_export_start with resume: true queues each again where it stands."
    )
}

/// `data_export_status`'s answer: counts, times and the bucket, never a file name.
pub fn status_answer(
    record: &Instance,
    run: Option<&Run>,
    progress: Option<&Progress>,
    report: Option<&Report>,
) -> Value {
    let binding = crate::data_store::export_binding(record);
    let current = |g: &str| binding.as_ref().is_some_and(|b| b.generation == g);
    let run = run.filter(|r| current(&r.generation));
    let progress = progress.filter(|p| current(&p.generation));
    let report = report.filter(|r| current(&r.generation));
    let mut notes: Vec<String> = Vec::new();
    match (&binding, run, progress, report) {
        (None, ..) => notes.push("The record names no Data export (data.export).".into()),
        (Some(_), None, _, _) => notes.push(
            "Not started: once an approved plan has bound this export, call data_export_start."
                .into(),
        ),
        (Some(_), Some(_), None, None) => notes.push(
            "Started, with no progress yet. If none appears within minutes, the Data Worker \
             may bind another export: plan and apply, then start again."
                .into(),
        ),
        (Some(_), Some(_), Some(p), Some(_)) if p.phase != "finished" => notes.push(
            "Retrying: the files not copied are being copied again, then the index and the \
             report are written again. The report shown is the last one, from before the retry."
                .into(),
        ),
        (Some(b), Some(_), _, Some(r)) => {
            if b.mode == export::Mode::DryRun {
                notes.push(
                    "Dry run finished: read the report, then propose data.export with mode \
                     run, approve it, plan and apply, and start it."
                        .into(),
                );
            }
            if r.by_state
                .get(export::state::FAILED)
                .is_some_and(|t| t.objects > 0)
                || r.by_state
                    .get(export::state::MISSING)
                    .is_some_and(|t| t.objects > 0)
            {
                notes.push(
                    "Some files failed or are missing: see failed_by_reason. \
                     data_export_start with retry: true copies them again, with no naming and \
                     no new round."
                        .into(),
                );
            }
        }
        _ => notes.push("In progress: call data_export_status again later.".into()),
    }
    if let Some(p) = progress.filter(|p| p.phase == "waiting") {
        notes.push(format!(
            "Waiting for {} large upload(s) to finish before the index is written; this \
             updates every five minutes.",
            p.pages
        ));
    }
    json!({
        "instance": record.id,
        "export": binding.as_ref().map(|b| json!({
            "bucket": b.bucket, "region": b.region, "mode": b.mode.as_str(),
            "generation": b.generation,
        })),
        "slot": crate::data_store::export(record).map(|_| crate::data_store::export_slot(record)),
        "run": run.map(|r| json!({ "started_ms": r.started_ms, "mode": r.mode })),
        "progress": progress.map(|p| json!({
            "phase": p.phase, "pages": p.pages, "updated_ms": p.updated_ms,
        })),
        "report": report,
        "notes": notes,
    })
}

async fn latest_run(cx: &Context<'_>, instance: &str) -> Result<Option<Run>> {
    Ok(
        match directory(cx.env, "setting.get", json!({ "key": run_key(instance) })).await? {
            Value::String(text) if !text.is_empty() => serde_json::from_str(&text).ok(),
            _ => None,
        },
    )
}

async fn audit(
    cx: &Context<'_>,
    record: &Instance,
    generation: &str,
) -> Result<(Option<Progress>, Option<Report>)> {
    let Some(bucket) = crate::data_store::export_audit_bucket(record) else {
        return Ok((None, None));
    };
    let bucket = pigeon_core::r2::Bucket {
        name: bucket.to_string(),
        jurisdiction: None,
    };
    let account = account(cx.env, record).await?;
    let progress = read_json(
        &account,
        &bucket,
        &export::progress_key(&record.id, generation),
    )
    .await;
    let report = read_json(
        &account,
        &bucket,
        &export::report_key(&record.id, generation),
    )
    .await;
    Ok((progress, report))
}

/// Runs each of `sqls` in turn on the store's main database: the last one's rows.
async fn store_sql(cx: &Context<'_>, record: &Instance, sqls: &[&str]) -> Result<Vec<Value>> {
    let statements: Vec<pigeon_ingest::index::Statement> = sqls
        .iter()
        .map(|sql| pigeon_ingest::index::Statement {
            sql: (*sql).into(),
            params: Vec::new(),
        })
        .collect();
    store_statements(cx, record, &statements).await
}

/// Runs each of `statements` in turn on the store's main database: the last one's rows.
async fn store_statements(
    cx: &Context<'_>,
    record: &Instance,
    statements: &[pigeon_ingest::index::Statement],
) -> Result<Vec<Value>> {
    let account = account(cx.env, record).await?;
    let token = account
        .bearer
        .as_deref()
        .ok_or_else(|| bad("The instance's account is not a linked one."))?;
    let name = crate::data_store::store_name(record);
    let db =
        crate::instances::data_apply::database_id(token, &account.id, &name, &mut None).await?;
    let mut rows = Vec::new();
    for statement in statements {
        rows = crate::instances::data_apply::d1(token, &account.id, &db, statement).await?;
    }
    Ok(rows)
}

/// The running copy's open lanes, read from the store's main database.
async fn open_lanes(cx: &Context<'_>, record: &Instance) -> Result<Vec<(u32, i64)>> {
    let rows = store_sql(cx, record, &[export::OPEN_LANES]).await?;
    Ok(rows
        .iter()
        .filter_map(|r| {
            Some((
                u32::try_from(r["lane"].as_i64()?).ok()?,
                r["after_seq"].as_i64()?,
            ))
        })
        .collect())
}

/// `data_export_start`.
pub(crate) async fn start(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let instance = args["instance"]
        .as_str()
        .filter(|i| !i.is_empty())
        .ok_or_else(|| bad("Choose an instance."))?;
    let restart = match &args["restart"] {
        Value::Null => false,
        v => v
            .as_bool()
            .ok_or_else(|| bad("restart must be true or false."))?,
    };
    let resume = match &args["resume"] {
        Value::Null => false,
        v => v
            .as_bool()
            .ok_or_else(|| bad("resume must be true or false."))?,
    };
    let retry = match &args["retry"] {
        Value::Null => false,
        v => v
            .as_bool()
            .ok_or_else(|| bad("retry must be true or false."))?,
    };
    let requeue = match &args["requeue"] {
        Value::Null => false,
        v => v
            .as_bool()
            .ok_or_else(|| bad("requeue must be true or false."))?,
    };
    if [restart, resume, retry, requeue]
        .iter()
        .filter(|x| **x)
        .count()
        > 1
    {
        return Err(bad("Choose one of restart, resume, retry or requeue."));
    }
    let record = crate::data_backup::authorized(cx, instance).await?;
    let binding = crate::data_store::export_binding(&record);
    let run = latest_run(cx, &record.id).await?;
    let (progress, report) = match &binding {
        Some(b) => audit(cx, &record, &b.generation).await?,
        None => (None, None),
    };
    let now = worker::js_sys::Date::now() as u64;
    if resume {
        if let Some(why) = resume_refusal(&record, run.as_ref(), progress.as_ref(), now) {
            return Err(bad(why));
        }
        let phase = progress.map(|p| p.phase).unwrap_or_default();
        return resume_lanes(cx, &record, &phase).await;
    }
    if requeue {
        if let Some(why) = requeue_refusal(&record, run.as_ref(), progress.as_ref()) {
            return Err(bad(why));
        }
        return requeue_large(cx, &record, now as i64).await;
    }
    if retry {
        if let Some(why) = retry_refusal(&record, run.as_ref(), progress.as_ref()) {
            return Err(bad(why));
        }
        let report =
            report.ok_or_else(|| bad("This finished export has no report to retry from."))?;
        return retry_run(cx, &record, &report).await;
    }
    if let Some(why) = start_refusal(&record, run.as_ref(), progress.as_ref(), restart, now) {
        return Err(bad(why));
    }
    let binding = binding.ok_or_else(|| bad("The record names no Data export."))?;
    let ledger = crate::instances::ledger(cx.env, &record.id).await?;
    let generation =
        crate::instances::data_plan::queue_generation_at(&record, ledger.backup_rescans)
            .ok_or_else(|| bad("The record names no Data export."))?;
    let account = account(cx.env, &record).await?;
    let token = account
        .bearer
        .as_deref()
        .ok_or_else(|| bad("The instance's account is not a linked one."))?;
    let queue = datastore::backup_queue(&crate::data_store::store_name(&record));
    let id = crate::instances::data_apply::backup_queue_id(token, &account.id, &queue).await?;
    pigeon_core::cloudflare::call_fresh(
        token,
        Method::Post,
        &format!("/accounts/{}/queues/{id}/messages", account.id),
        Some(&json!({ "body": first_step(&generation, &binding.generation), "content_type": "json" })),
    )
    .await?;
    let run = Run {
        generation: binding.generation.clone(),
        mode: binding.mode.as_str().into(),
        started_ms: now,
    };
    directory(
        cx.env,
        "setting.put",
        json!({ "key": run_key(&record.id), "value": serde_json::to_string(&run)?,
                "ttl_ms": RUN_KEPT_MS }),
    )
    .await?;
    Ok(json!({
        "instance": record.id,
        "bucket": binding.bucket,
        "mode": binding.mode.as_str(),
        "generation": binding.generation,
        "queued": true,
        "note": "The Data Worker names every file, then (a run) copies them, writes the index \
                 files and the README, in bounded steps on the backup queue. Follow it with \
                 data_export_status.",
    }))
}

/// Pick up `record`'s stalled run in `phase`: each open lane again where it stands, or the
/// index ([`resume_messages`]).
async fn resume_lanes(cx: &Context<'_>, record: &Instance, phase: &str) -> Result<Value> {
    let binding = crate::data_store::export_binding(record)
        .ok_or_else(|| bad("The record names no Data export."))?;
    let open = open_lanes(cx, record).await?;
    if export::resume_plan(phase, &open).is_empty() {
        return Err(bad(
            "Every copy lane is done: the export is waiting on its large copies or its index, \
             not on a lane. Nothing is queued.",
        ));
    }
    let ledger = crate::instances::ledger(cx.env, &record.id).await?;
    let generation =
        crate::instances::data_plan::queue_generation_at(record, ledger.backup_rescans)
            .ok_or_else(|| bad("The record names no Data export."))?;
    let account = account(cx.env, record).await?;
    let token = account
        .bearer
        .as_deref()
        .ok_or_else(|| bad("The instance's account is not a linked one."))?;
    let queue = datastore::backup_queue(&crate::data_store::store_name(record));
    let id = crate::instances::data_apply::backup_queue_id(token, &account.id, &queue).await?;
    for message in resume_messages(&generation, &binding.generation, phase, &open) {
        pigeon_core::cloudflare::call_fresh(
            token,
            Method::Post,
            &format!("/accounts/{}/queues/{id}/messages", account.id),
            Some(&json!({ "body": message, "content_type": "json" })),
        )
        .await?;
    }
    Ok(json!({
        "instance": record.id,
        "generation": binding.generation,
        "resumed": open.iter().map(|(lane, after_seq)| json!({"lane": lane, "after_seq": after_seq})).collect::<Vec<_>>(),
        "phase": phase,
        "note": "Queued again where it stands: each open lane, or (none open) the index. \
                 Follow it with data_export_status: its progress moves within minutes.",
    }))
}

/// Retry `record`'s finished run: refused while the store holds unnamed files; else its lanes
/// start afresh with the retry's own and the retry's first page is queued.
async fn retry_run(cx: &Context<'_>, record: &Instance, report: &Report) -> Result<Value> {
    let binding = crate::data_store::export_binding(record)
        .ok_or_else(|| bad("The record names no Data export."))?;
    let blobs = store_sql(cx, record, &[export::COUNT_BLOBS])
        .await?
        .first()
        .and_then(|r| r["n"].as_i64())
        .ok_or_else(|| bad("The store did not answer how many files it holds."))?;
    if let Some(why) = unnamed_refusal(blobs, report) {
        return Err(bad(why));
    }
    if !open_lanes(cx, record).await?.is_empty() {
        return Err(bad(
            "A copy lane is still open, so a retry is already queued or running: follow it \
             with data_export_status.",
        ));
    }
    store_sql(cx, record, export::RETRY_START).await?;
    let ledger = crate::instances::ledger(cx.env, &record.id).await?;
    let generation =
        crate::instances::data_plan::queue_generation_at(record, ledger.backup_rescans)
            .ok_or_else(|| bad("The record names no Data export."))?;
    let account = account(cx.env, record).await?;
    let token = account
        .bearer
        .as_deref()
        .ok_or_else(|| bad("The instance's account is not a linked one."))?;
    let queue = datastore::backup_queue(&crate::data_store::store_name(record));
    let id = crate::instances::data_apply::backup_queue_id(token, &account.id, &queue).await?;
    pigeon_core::cloudflare::call_fresh(
        token,
        Method::Post,
        &format!("/accounts/{}/queues/{id}/messages", account.id),
        Some(&json!({ "body": retry_message(&generation, &binding.generation), "content_type": "json" })),
    )
    .await?;
    Ok(json!({
        "instance": record.id,
        "generation": binding.generation,
        "queued": true,
        "note": "Retrying: the files not copied are copied again, with no naming, then the \
                 index and the report are written again. Follow it with data_export_status.",
    }))
}

/// The large uploads still queued, with how each last moved; an error names the plan that adds
/// the tracking when the store has not had it applied.
async fn queued_rows(cx: &Context<'_>, record: &Instance) -> Result<Vec<Value>> {
    store_sql(cx, record, &[export::SELECT_QUEUED])
        .await
        .map_err(|e| {
            bad(format!(
                "The large uploads could not be read ({e}); if the store lacks export_large, \
                 plan and apply the Data Worker that adds it."
            ))
        })
}

/// Queue again `record`'s large uploads quiet for [`export::REQUEUE_IDLE_MS`], each from its
/// first part on a new chain, so its earlier one stops itself.
async fn requeue_large(cx: &Context<'_>, record: &Instance, now: i64) -> Result<Value> {
    let binding = crate::data_store::export_binding(record)
        .ok_or_else(|| bad("The record names no Data export."))?;
    let rows = queued_rows(cx, record).await?;
    if rows.is_empty() {
        return Err(bad(
            "No large upload is queued, so there is nothing to queue again: follow the export \
             with data_export_status.",
        ));
    }
    let quiet: Vec<&Value> = rows
        .iter()
        .filter(|r| export::requeue_wanted(r["touched_ms"].as_f64().map(|t| t as i64), now))
        .collect();
    if quiet.is_empty() {
        return Err(bad(format!(
            "All {} large upload(s) moved within the last 20 minutes, so none is queued again: \
             follow them with data_export_status.",
            rows.len()
        )));
    }
    let ledger = crate::instances::ledger(cx.env, &record.id).await?;
    let generation =
        crate::instances::data_plan::queue_generation_at(record, ledger.backup_rescans)
            .ok_or_else(|| bad("The record names no Data export."))?;
    let account = account(cx.env, record).await?;
    let token = account
        .bearer
        .as_deref()
        .ok_or_else(|| bad("The instance's account is not a linked one."))?;
    let queue = datastore::backup_queue(&crate::data_store::store_name(record));
    let id = crate::instances::data_apply::backup_queue_id(token, &account.id, &queue).await?;
    let mut requeued = Vec::new();
    for row in quiet {
        let sha = row["sha256"].as_str().unwrap_or_default();
        let again = store_statements(
            cx,
            record,
            &[pigeon_ingest::index::Statement {
                sql: export::REQUEUE_LARGE.into(),
                params: vec![json!(sha), json!(now)],
            }],
        )
        .await?;
        let chain = again
            .first()
            .and_then(|r| r["chain"].as_f64())
            .unwrap_or(0.0) as u32;
        let text = |f: &str| row[f].as_str().unwrap_or_default().to_string();
        let large = export::Large::fresh(
            sha,
            &text("path"),
            &text("r2_key"),
            row["size"].as_f64().unwrap_or(0.0) as u64,
            &text("content_type"),
            row["modified"]
                .as_str()
                .filter(|m| !m.is_empty())
                .map(str::to_string),
            chain,
        );
        let message = Message::Export {
            generation: generation.clone(),
            export: binding.generation.clone(),
            step: Step::Large(Box::new(large)),
        };
        pigeon_core::cloudflare::call_fresh(
            token,
            Method::Post,
            &format!("/accounts/{}/queues/{id}/messages", account.id),
            Some(&json!({ "body": message, "content_type": "json" })),
        )
        .await?;
        requeued
            .push(json!({ "seq": row["seq"].as_f64().map(|n| n as i64), "folder": row["folder"] }));
    }
    Ok(json!({
        "instance": record.id,
        "generation": binding.generation,
        "requeued": requeued,
        "moving": rows.len() - requeued.len(),
        "note": "Queued again from the first part; an earlier upload of the same file stops \
                 itself at its next step. Follow them with data_export_status.",
    }))
}

/// `data_export_status`.
pub(crate) async fn status(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let instance = args["instance"]
        .as_str()
        .filter(|i| !i.is_empty())
        .ok_or_else(|| bad("Choose an instance."))?;
    let record = crate::data_backup::authorized(cx, instance).await?;
    let run = latest_run(cx, &record.id).await?;
    let (progress, report) = match crate::data_store::export_binding(&record) {
        Some(b) => audit(cx, &record, &b.generation).await?,
        None => (None, None),
    };
    let mut answer = status_answer(&record, run.as_ref(), progress.as_ref(), report.as_ref());
    let current = progress.as_ref().filter(|p| {
        crate::data_store::export_binding(&record).is_some_and(|b| b.generation == p.generation)
    });
    if current.is_some_and(|p| export::RESUMABLE.contains(&p.phase.as_str())) {
        let now = worker::js_sys::Date::now() as i64;
        match queued_rows(cx, &record).await {
            Ok(rows) => {
                let uploads = large_uploads(&rows, now);
                if let (Some(note), Some(notes)) =
                    (quiet_note(&uploads), answer["notes"].as_array_mut())
                {
                    notes.push(json!(note));
                }
                answer["large_uploads"] = json!(uploads);
            }
            Err(e) => {
                if let Some(notes) = answer["notes"].as_array_mut() {
                    notes.push(json!(e.to_string()));
                }
            }
        }
    }
    if stalled(current, worker::js_sys::Date::now() as u64) {
        let phase = current.map(|p| p.phase.as_str()).unwrap_or_default();
        let note = match open_lanes(cx, &record).await {
            Ok(open) if phase != "copying" => {
                answer["open_lanes"] = json!(
                    open.iter()
                        .map(|(lane, after_seq)| json!({"lane": lane, "after_seq": after_seq}))
                        .collect::<Vec<_>>()
                );
                format!(
                    "Stalled: {phase} has not moved for two hours or more, so its next step is \
                     no longer queued (most likely in the backup queue's dead-letter queue). \
                     data_export_start with resume: true queues it again where it stands."
                )
            }
            Ok(open) if open.is_empty() => "No progress for two hours, but every copy lane is \
                done: the export is waiting on its large copies or its index."
                .to_string(),
            Ok(open) => {
                answer["open_lanes"] = json!(
                    open.iter()
                        .map(|(lane, after_seq)| json!({"lane": lane, "after_seq": after_seq}))
                        .collect::<Vec<_>>()
                );
                stalled_note(open.len())
            }
            Err(e) => format!("No progress for two hours; its lanes could not be read: {e}"),
        };
        if let Some(notes) = answer["notes"].as_array_mut() {
            notes.push(json!(note));
        }
    }
    Ok(answer)
}
