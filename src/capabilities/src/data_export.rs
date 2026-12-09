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
                unless restart is true and it has not moved for a day. Follow it with \
                data_export_status.",
            input_schema: json!({
                "type": "object", "additionalProperties": false,
                "properties": {
                    "instance": {"type": "string"},
                    "restart": {"type": "boolean",
                        "description": "Start again an export that stalled (no progress for a day)."}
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
                failures by reason. Never names a file.",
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
                    "Some files failed or are missing: see failed_by_reason. A new round \
                     (data.export.round + 1) tries the failed ones again and keeps every name."
                        .into(),
                );
            }
        }
        _ => notes.push("In progress: call data_export_status again later.".into()),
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
    let record = crate::data_backup::authorized(cx, instance).await?;
    let binding = crate::data_store::export_binding(&record);
    let run = latest_run(cx, &record.id).await?;
    let (progress, _) = match &binding {
        Some(b) => audit(cx, &record, &b.generation).await?,
        None => (None, None),
    };
    let now = worker::js_sys::Date::now() as u64;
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
    Ok(status_answer(
        &record,
        run.as_ref(),
        progress.as_ref(),
        report.as_ref(),
    ))
}
