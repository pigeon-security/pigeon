//! `data_dehydrate_verify` and `data_dehydrate_status` (docs/plans/data-dehydrate.md): proving
//! that a frozen Data store's B2 backup holds every R2 object, and following that proof. The
//! check itself runs in the Data Worker (`src/data-worker/src/dehydrate.rs`), one bounded page
//! per delivery on the backup queue; these tools queue it and read its progress and report from
//! the Jobs audit. Neither names an object: the manifest that does stays in the tenant's B2.

use pigeon_core::mcp::Tool;
use pigeon_ingest::backup_inventory::Message;
use pigeon_ingest::datastore;
use pigeon_ingest::dehydrate::{self, Progress, Report, State, Totals};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Env, Error, Method, Result};

use crate::Context;
use crate::data_store::{Dehydrate, DehydrateReport};
use crate::instances::record::{AccountRef, Instance};
use crate::users::directory;

pub(crate) const VERIFY: &str = "data_dehydrate_verify";
pub(crate) const STATUS: &str = "data_dehydrate_status";

/// How long the latest verify run is remembered.
const RUN_KEPT_MS: i64 = 180 * 24 * 3_600_000;

/// The largest report or progress object read.
pub(crate) const AUDIT_BYTES: usize = 64 * 1024;

fn bad(why: impl Into<String>) -> Error {
    Error::RustError(why.into())
}

pub fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: VERIFY,
            description: "Queue a check that a frozen Data store's B2 backup holds every R2 \
                object (docs/plans/data-dehydrate.md): the Data Worker lists R2 in bounded \
                pages and HEADs each object's B2 copy for its length, SHA-256, R2 key and an \
                active lock at least min_retention_days (default 30) from now, after checking \
                the bucket is private, has default Governance retention, its key has no \
                delete, bypass or retention-change rights and no lifecycle rule hides or \
                deletes backup files. It writes a restore manifest to B2 and a report to the \
                Jobs audit. Refused unless data.dehydrate.state is frozen. Follow it with \
                data_dehydrate_status. Deletes nothing.",
            input_schema: json!({
                "type": "object", "additionalProperties": false,
                "properties": {
                    "instance": {"type": "string"},
                    "min_retention_days": {"type": "integer", "minimum": dehydrate::MIN_RETENTION_DAYS, "maximum": 36500,
                        "description": "The shortest remaining lock a copy may have; default 30."}
                },
                "required": ["instance"]
            }),
        },
        Tool {
            name: STATUS,
            description: "Read a Data store's dehydration (docs/plans/data-dehydrate.md): its \
                state, the latest verify run's progress (pages done, objects checked), totals \
                per outcome (ok, missing, mismatch, lock_short, unreadable, and \
                unreadable_by_reason: too_large_unhashed, r2_read_failed, b2_head_failed), the \
                bucket-level \
                checks, the manifest's B2 location and digest, and the report's time. When the \
                run proved every object ok while the store stayed frozen, the record moves to \
                verified with the report's digest. Never names an object.",
            input_schema: json!({
                "type": "object", "additionalProperties": false,
                "properties": { "instance": {"type": "string"} },
                "required": ["instance"]
            }),
        },
    ]
}

/// The latest verify run of an instance, as `data_dehydrate_verify` queued it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Run {
    /// The run's generation: the ms it was requested at, in decimal.
    pub generation: String,
    pub requested_ms: u64,
    /// The record's frozen-since time it checked under.
    pub frozen_since_ms: u64,
    pub min_retention_days: u32,
}

/// The Directory key of an instance's latest verify run.
pub fn run_key(instance: &str) -> String {
    format!("dehydrate_run:{instance}")
}

/// Why `data_dehydrate_verify` may not run for `record`, if it may not.
pub fn verify_refusal(record: &Instance) -> Option<String> {
    match crate::data_store::dehydrate(record) {
        Some(d) if d.state == State::Frozen => None,
        Some(d) => Some(format!(
            "data_dehydrate_verify needs data.dehydrate.state = frozen; it is {}{}",
            d.state.as_str(),
            if d.state == State::Verified {
                ": propose frozen again to verify anew"
            } else {
                ""
            }
        )),
        None => Some(
            "data_dehydrate_verify needs the Data store frozen first: propose data.dehydrate \
             {state: frozen} and approve it with the passkey, then plan and apply"
                .into(),
        ),
    }
}

/// The first page's message of a run: on the backup queue, under the inventory `generation`
/// the Data Worker binds (`data_plan::backup_generation_at`), from the start of the bucket.
pub fn first_page(generation: &str, run: &Run) -> Message {
    Message::Verify {
        generation: generation.into(),
        run: run.generation.clone(),
        page: 0,
        cursor: None,
        frozen_since_ms: run.frozen_since_ms,
        min_retention_days: run.min_retention_days,
        totals: Totals::default(),
        bucket_checks: None,
    }
}

/// The record once `report` proves the backup: `verified` with the report's generation and
/// digest, when the record is still frozen since the run's time and the report is that run's.
/// `None` otherwise.
pub fn verified_record(record: &Instance, run: &Run, report: &Report) -> Option<Instance> {
    let d = crate::data_store::dehydrate(record)?;
    (d.state == State::Frozen
        && d.since_ms == run.frozen_since_ms
        && report.frozen_since_ms == d.since_ms
        && report.generation == run.generation
        && report.instance == record.id
        && report.verified())
    .then(|| {
        crate::data_store::with_dehydrate(
            record,
            Some(Dehydrate {
                state: State::Verified,
                since_ms: d.since_ms,
                report: Some(DehydrateReport {
                    generation: report.generation.clone(),
                    digest: report.digest(),
                    manifest: None,
                }),
            }),
        )
    })
}

/// `data_dehydrate_status`'s answer, from the record, the latest run, its progress and its
/// report. Counts, times and digests only: never an object name.
pub fn status_answer(
    record: &Instance,
    run: Option<&Run>,
    progress: Option<&Progress>,
    report: Option<&Report>,
) -> Value {
    let d = crate::data_store::dehydrate(record);
    let progress = progress.filter(|p| run.is_some_and(|r| r.generation == p.generation));
    let report = report.filter(|r| run.is_some_and(|run| run.generation == r.generation));
    let totals = report
        .map(|r| (r.counts, r.bytes, r.r2_objects))
        .or(progress.map(|p| (p.totals.counts, p.totals.bytes, p.totals.objects)));
    let checks = report
        .map(|r| r.bucket_checks.clone())
        .or(progress.map(|p| p.bucket_checks.clone()));
    let mut notes: Vec<String> = Vec::new();
    match (d.map(|d| d.state), run, report) {
        (None, _, _) => notes.push(
            "The store is not being dehydrated: propose data.dehydrate {state: frozen} first."
                .into(),
        ),
        (Some(State::Frozen), None, _) => {
            notes.push("No verify run yet: call data_dehydrate_verify.".into())
        }
        (Some(State::Frozen), Some(_), None) => notes
            .push("The verify run is in progress: call data_dehydrate_status again later.".into()),
        (Some(State::Frozen), Some(_), Some(r)) if !r.verified() => notes.push(match &r.stopped {
            Some(why) => format!("The verify run stopped: {why}. Fix it, then verify again."),
            None if r.counts.unreadable > 0 => "Not every object is ok, and some are unreadable: \
                     read totals.unreadable_by_reason before a rescan (a rescan cannot fix \
                     too_large_unhashed; r2_read_failed and b2_head_failed are usually \
                     transient: verify again). Then run a rescan (instance_plan \
                     {data_backup_rescan: true}) for the rest, wait for data_backup_status to \
                     finish, then verify again."
                .into(),
            None => "Not every object is ok: run a rescan (instance_plan {data_backup_rescan: \
                     true}), wait for data_backup_status to finish, then verify again."
                .into(),
        }),
        (Some(State::Verified), _, _) => notes.push(
            "Verified: instance_plan now plans the R2 bucket's deletion (with the passkey), \
             or retire the instance."
                .into(),
        ),
        (Some(State::Dehydrated), _, _) => notes.push(
            "Dehydrated: the R2 bucket is deleted; the B2 backup and its manifest remain.".into(),
        ),
        _ => {}
    }
    json!({
        "instance": record.id,
        "state": d.map(|d| d.state.as_str()),
        "since_ms": d.map(|d| d.since_ms),
        "record_report": d.and_then(|d| d.report.as_ref()).map(|r| json!({
            "generation": r.generation, "digest": r.digest,
            "manifest": r.manifest.as_ref().map(|m| json!({
                "bucket": m.bucket, "index": m.index, "parts": m.parts, "digest": m.digest })),
        })),
        "run": run.map(|r| json!({
            "generation": r.generation, "requested_ms": r.requested_ms,
            "frozen_since_ms": r.frozen_since_ms, "min_retention_days": r.min_retention_days,
        })),
        "progress": progress.map(|p| json!({
            "pages_done": p.pages_done,
            "objects_checked": p.totals.counts.total(),
            "updated_ms": p.updated_ms,
        })),
        "totals": totals.map(|(c, bytes, objects)| json!({
            "r2_objects": objects, "bytes": bytes,
            "ok": c.ok, "missing": c.missing, "mismatch": c.mismatch,
            "lock_short": c.lock_short, "unreadable": c.unreadable,
            "unreadable_by_reason": c.unreadable_by_reason,
        })),
        "bucket_checks": checks,
        "manifest": report.and_then(|r| r.manifest.as_ref()).map(|m| json!({
            "bucket": m.bucket, "index": m.index, "parts": m.parts, "digest": m.digest,
        })),
        "report": report.map(|r| json!({
            "finished_ms": r.finished_ms,
            "digest": r.digest(),
            "verified": r.verified(),
            "stopped": r.stopped,
            "newest_uploaded_ms": r.newest_uploaded_ms,
            "min_retain_until_ms": r.min_retain_until_ms,
        })),
        "notes": notes,
    })
}

/// The linked account of `record`, checked against its record.
pub(crate) async fn account(env: &Env, record: &Instance) -> Result<pigeon_core::Account> {
    let host = env.var("PLATFORM_HOST")?.to_string();
    let account = crate::linked::account_for(env, &host, &record.id).await?;
    if let AccountRef::Linked { account_id } = &record.account
        && account_id.as_deref() != Some(account.id.as_str())
    {
        return Err(bad("The linked account differs from the approved account."));
    }
    Ok(account)
}

pub(crate) fn audit_bucket(record: &Instance) -> Result<pigeon_core::r2::Bucket> {
    crate::data_store::backup_audit_bucket(record)
        .map(|bucket| pigeon_core::r2::Bucket {
            name: bucket.to_string(),
            jurisdiction: None,
        })
        .ok_or_else(|| bad("Dehydrating needs the instance's Jobs audit bucket for its report."))
}

pub(crate) async fn read_json<T: serde::de::DeserializeOwned>(
    account: &pigeon_core::Account,
    bucket: &pigeon_core::r2::Bucket,
    key: &str,
) -> Option<T> {
    let token = account.bearer.as_deref()?;
    let body = pigeon_core::r2::get_bounded_with(token, &account.id, bucket, key, AUDIT_BYTES)
        .await
        .ok()
        .flatten()?;
    serde_json::from_slice(&body).ok()
}

/// The latest verify run of `instance`, if one was queued.
pub(crate) async fn latest_run(env: &Env, instance: &str) -> Result<Option<Run>> {
    Ok(
        match directory(env, "setting.get", json!({ "key": run_key(instance) })).await? {
            Value::String(text) if !text.is_empty() => serde_json::from_str(&text).ok(),
            _ => None,
        },
    )
}

/// The work that stops a freeze: unfinished ingest runs, an unfinished publishing job, an
/// enabled mail import and an unfinished backup inventory, each named.
pub(crate) async fn unfinished(env: &Env, record: &Instance) -> Result<Vec<String>> {
    let id = record.id.as_str();
    let mut out = Vec::new();
    for run in crate::ingest::unfinished(env, id).await? {
        out.push(format!("ingest run {run} is not finished"));
    }
    if let Value::String(text) = directory(
        env,
        "setting.get",
        json!({ "key": crate::github::deploy_key(id) }),
    )
    .await?
        && let Ok(row) = serde_json::from_str::<Value>(&text)
        && matches!(row["state"].as_str(), Some("pending" | "running"))
    {
        out.push("a publishing job is not finished".into());
    }
    if crate::data_store::mail_import_enabled(record) {
        out.push("a historical mail import is enabled (data-ingest-email): turn it off".into());
    }
    if crate::data_store::backup(record).is_some()
        && record.account != AccountRef::Home
        && let Ok(bucket) = audit_bucket(record)
    {
        let ledger = crate::instances::ledger(env, id).await?;
        if let Some(generation) =
            crate::instances::data_plan::backup_generation_at(record, ledger.backup_rescans)
        {
            let account = account(env, record).await?;
            let progress: Option<pigeon_ingest::backup_inventory::Progress> = read_json(
                &account,
                &bucket,
                &pigeon_ingest::backup_inventory::progress_key(id, &generation),
            )
            .await;
            if ledger.backup_inventory.as_deref() == Some(generation.as_str())
                && progress.is_some_and(|p| {
                    p.generation == generation
                        && p.state == pigeon_ingest::backup_inventory::ProgressState::InProgress
                })
            {
                out.push("the backup inventory is not finished (data_backup_status)".into());
            }
        }
    }
    Ok(out)
}

/// Saves the platform's own change of `data.dehydrate` (`data_store::dehydrate_system_problem`
/// says which), compared against `current` as stored.
pub(crate) async fn save(env: &Env, current: &Instance, next: &Instance) -> Result<()> {
    if let Some(why) = crate::data_store::dehydrate_system_problem(current, next) {
        return Err(bad(why));
    }
    let saved = directory(
        env,
        "instance.dehydrate_save",
        json!({ "instance": current.id, "base": current, "record": serde_json::to_string(next)? }),
    )
    .await?;
    if saved != true {
        return Err(bad(
            "the instance changed while its dehydrate state was saved: read the status again",
        ));
    }
    Ok(())
}

/// `data_dehydrate_verify`.
pub(crate) async fn verify(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let instance = args["instance"]
        .as_str()
        .filter(|i| !i.is_empty())
        .ok_or_else(|| bad("Choose an instance."))?;
    let min_retention_days = match &args["min_retention_days"] {
        Value::Null => dehydrate::MIN_RETENTION_DAYS,
        v => v
            .as_u64()
            .filter(|d| (u64::from(dehydrate::MIN_RETENTION_DAYS)..=36500).contains(d))
            .ok_or_else(|| bad("min_retention_days must be an integer from 30 to 36500."))?
            as u32,
    };
    let record = crate::data_backup::authorized(cx, instance).await?;
    if let Some(why) = verify_refusal(&record) {
        return Err(bad(why));
    }
    let d = crate::data_store::dehydrate(&record)
        .cloned()
        .ok_or_else(|| bad("the store is not frozen"))?;
    audit_bucket(&record)?;
    let ledger = crate::instances::ledger(cx.env, &record.id).await?;
    let generation =
        crate::instances::data_plan::backup_generation_at(&record, ledger.backup_rescans)
            .ok_or_else(|| bad("Dehydrating needs the store's B2 backup (data.backup)."))?;
    let account = account(cx.env, &record).await?;
    let token = account
        .bearer
        .as_deref()
        .ok_or_else(|| bad("The instance's account is not a linked one."))?;
    let queue = datastore::backup_queue(&crate::data_store::store_name(&record));
    let id = crate::instances::data_apply::backup_queue_id(token, &account.id, &queue).await?;
    let requested_ms = worker::js_sys::Date::now() as u64;
    let run = Run {
        generation: requested_ms.to_string(),
        requested_ms,
        frozen_since_ms: d.since_ms,
        min_retention_days,
    };
    pigeon_core::cloudflare::call_fresh(
        token,
        Method::Post,
        &format!("/accounts/{}/queues/{id}/messages", account.id),
        Some(&json!({ "body": first_page(&generation, &run), "content_type": "json" })),
    )
    .await?;
    directory(
        cx.env,
        "setting.put",
        json!({ "key": run_key(&record.id), "value": serde_json::to_string(&run)?,
                "ttl_ms": RUN_KEPT_MS }),
    )
    .await?;
    Ok(json!({
        "instance": record.id,
        "generation": run.generation,
        "queued": true,
        "min_retention_days": min_retention_days,
        "note": "The Data Worker checks the bucket in bounded pages on the backup queue. Follow \
                 it with data_dehydrate_status; the record moves to verified once every object \
                 is ok.",
    }))
}

/// `data_dehydrate_status`.
pub(crate) async fn status(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let instance = args["instance"]
        .as_str()
        .filter(|i| !i.is_empty())
        .ok_or_else(|| bad("Choose an instance."))?;
    let record = crate::data_backup::authorized(cx, instance).await?;
    let run = latest_run(cx.env, &record.id).await?;
    let (progress, report) = match (&run, crate::data_store::dehydrate(&record)) {
        (Some(run), Some(_)) if record.account != AccountRef::Home => {
            let account = account(cx.env, &record).await?;
            let bucket = audit_bucket(&record)?;
            let progress: Option<Progress> = read_json(
                &account,
                &bucket,
                &dehydrate::progress_key(&record.id, &run.generation),
            )
            .await;
            let report: Option<Report> = read_json(
                &account,
                &bucket,
                &dehydrate::report_key(&record.id, &run.generation),
            )
            .await;
            (progress, report)
        }
        _ => (None, None),
    };
    let mut record = record;
    let mut moved = false;
    if let (Some(run), Some(report)) = (&run, &report)
        && let Some(next) = verified_record(&record, run, report)
    {
        save(cx.env, &record, &next).await?;
        record = next;
        moved = true;
    }
    let mut out = status_answer(&record, run.as_ref(), progress.as_ref(), report.as_ref());
    out["moved_to_verified"] = json!(moved);
    Ok(out)
}
