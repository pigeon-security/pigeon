//! `data_backup_status`: a Data store's B2 backup, read only (docs/plans/backblaze-backup.md,
//! "Progress"). Its configuration (never its key), its inventory generations and progress, its
//! queues' backlog and consumers, and totals of the Jobs audit receipts, paged with a bounded
//! scan. It names no object: neither the receipts nor the inventory progress hold one.

use pigeon_core::mcp::Tool;
use pigeon_ingest::backup_inventory::{Progress, ProgressState, progress_key};
use pigeon_ingest::datastore;
use serde::Serialize;
use serde_json::{Value, json};
use worker::{Error, Result};

use crate::Context;
use crate::instances::data_plan::{self, QueueConsumer};
use crate::instances::plan::Ledger;
use crate::instances::record::{AccountRef, Instance};

pub(crate) const STATUS: &str = "data_backup_status";
const DESCRIPTION: &str = "Read a Data store's B2 backup: its destination bucket and region (never its key), the current and last-queued inventory generations and whether that inventory is in progress or finished, the backup queue's and DLQ's backlog where the provider reports it, the queue's consumers, and totals of the Jobs audit receipts (copied, duplicate, failed, missing, their bytes, the failures grouped by reason (category, HTTP status and B2 error code) and the last receipt's time). Receipts are read in bounded pages: pass `next_cursor` back as `cursor`; `partial` says when more remain. Names no object.";

/// Receipts read in one call, by default and at most.
pub const RECEIPTS_DEFAULT: u32 = 100;
pub const RECEIPTS_MAX: u32 = 200;
/// The largest receipt read; a receipt is a few hundred bytes.
const RECEIPT_BYTES: usize = 16 * 1024;

pub fn tool() -> Tool {
    Tool {
        name: STATUS,
        description: DESCRIPTION,
        input_schema: json!({
            "type": "object", "additionalProperties": false,
            "properties": {
                "instance": {"type": "string"},
                "cursor": {"type": "string", "description": "The previous answer's receipts.next_cursor, to total the next page of receipts."},
                "limit": {"type": "integer", "minimum": 1, "maximum": RECEIPTS_MAX,
                    "description": "Receipts to read in this call; default 100."}
            },
            "required": ["instance"]
        }),
    }
}

/// The Jobs audit prefix of `instance`'s backup receipts, escaped as the receipts' keys are.
pub fn receipts_prefix(instance: &str) -> String {
    format!(
        "audit/v1/instances/{}/jobs/backblaze-backup/",
        instance.replace('/', "%2F")
    )
}

/// Totals of backup receipts. A receipt is one terminal attempt for one object: a copy
/// retried after its receipt was written can count twice.
#[derive(Serialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    /// Receipts read in this page.
    pub scanned: u64,
    /// Written to B2.
    pub copied: u64,
    /// Already in B2 with the same bytes.
    pub duplicate: u64,
    /// Failed after their retries.
    pub failed: u64,
    /// Gone, replaced or excluded before their copy: nothing to copy.
    pub missing: u64,
    /// Receipts that were not backup receipts of this instance, or could not be read.
    pub unreadable: u64,
    pub bytes: Bytes,
    /// The newest receipt's finish time in this page, ms since the epoch.
    pub last_receipt_ms: Option<u64>,
    /// The failed receipts by their reason: a fixed category, the HTTP status and B2's error
    /// code, most frequent first. A receipt written before reasons were recorded counts
    /// under `unknown`.
    pub failures_by_reason: Vec<FailureGroup>,
}

/// One reason failed receipts share, and how many did.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct FailureGroup {
    pub category: String,
    pub status: Option<u16>,
    pub code: Option<String>,
    pub count: u64,
}

/// The most distinct reasons a page keeps; the rest count under `other`.
pub const FAILURE_GROUPS_MAX: usize = 32;

#[derive(Serialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Bytes {
    pub copied: u64,
    pub duplicate: u64,
    pub failed: u64,
}

impl Totals {
    /// Adds one receipt object's bytes to the totals: a `backblaze-backup` record of
    /// `instance` (`pigeon_ingest::audit::terminal_object`).
    pub fn add(&mut self, instance: &str, receipt: &[u8]) {
        self.scanned += 1;
        let Ok(record) = serde_json::from_slice::<Value>(receipt) else {
            self.unreadable += 1;
            return;
        };
        if record["job_type"] != "backblaze-backup" || record["instance_id"] != instance {
            self.unreadable += 1;
            return;
        }
        let job = &record["job"];
        let count = |field: &str| job["counts"][field].as_u64().unwrap_or(0);
        match job["outcome"].as_str() {
            Some("succeeded") if count("stored") > 0 => {
                self.copied += 1;
                self.bytes.copied += count("bytes_written");
            }
            Some("succeeded") if count("duplicates") > 0 => {
                self.duplicate += 1;
                self.bytes.duplicate += count("bytes_read");
            }
            Some("succeeded") => self.missing += 1,
            Some(_) => {
                self.failed += 1;
                self.bytes.failed += count("bytes_read");
                self.add_failure(&job["reason"]);
            }
            None => {
                self.unreadable += 1;
                return;
            }
        }
        if let Some(finished) = job["finished_ms"].as_u64() {
            self.last_receipt_ms = self.last_receipt_ms.max(Some(finished));
        }
    }

    /// Counts one failed receipt under its reason, read again as the receipt's own fixed
    /// shape so that nothing else reaches the answer.
    fn add_failure(&mut self, reason: &Value) {
        use pigeon_ingest::audit::{FailureCategory, FailureReason};
        let (category, status, code) = if reason.is_null() {
            ("unknown".to_string(), None, None)
        } else {
            let category = serde_json::from_value::<FailureCategory>(reason["category"].clone())
                .ok()
                .and_then(|c| serde_json::to_value(c).ok())
                .and_then(|c| c.as_str().map(str::to_string))
                .unwrap_or_else(|| "other".into());
            let status = reason["status"]
                .as_u64()
                .and_then(|s| u16::try_from(s).ok())
                .filter(|s| (100..=599).contains(s));
            let code = reason["code"].as_str().and_then(FailureReason::clean_code);
            (category, status, code)
        };
        // The last slot is kept for `other`, so a page holds at most FAILURE_GROUPS_MAX.
        let (category, status, code) = if self.failures_by_reason.len() + 1 < FAILURE_GROUPS_MAX
            || self
                .failures_by_reason
                .iter()
                .any(|g| g.category == category && g.status == status && g.code == code)
        {
            (category, status, code)
        } else {
            ("other".to_string(), None, None)
        };
        let index = match self
            .failures_by_reason
            .iter()
            .position(|g| g.category == category && g.status == status && g.code == code)
        {
            Some(index) => index,
            None => {
                self.failures_by_reason.push(FailureGroup {
                    category,
                    status,
                    code,
                    count: 0,
                });
                self.failures_by_reason.len() - 1
            }
        };
        self.failures_by_reason[index].count += 1;
        self.failures_by_reason.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.category.cmp(&b.category))
        });
    }
}

/// The note an answer carries when its receipt totals are one page of several.
pub const PARTIAL: &str = "The receipt totals cover this page only: pass next_cursor back as cursor for the next, and add them up.";

/// The receipts part of the answer: this page's totals, whether they are partial (more pages
/// follow `next`, or this page followed a cursor), and the cursor to pass back.
pub fn receipts(totals: &Totals, next: Option<String>, from_cursor: bool) -> Value {
    let mut out = serde_json::to_value(totals).unwrap_or_default();
    out["partial"] = json!(next.is_some() || from_cursor);
    out["next_cursor"] = json!(next);
    out
}

/// The inventory part of the answer: the generation the Worker binds now, the one last
/// queued, and the progress the Data Worker keeps for the current one (`progress`), if any.
pub fn inventory(instance: &Instance, ledger: &Ledger, progress: Option<&[u8]>) -> Value {
    let current = data_plan::backup_generation_at(instance, ledger.backup_rescans);
    let queued = ledger.backup_inventory.clone();
    let progress = progress.and_then(|body| serde_json::from_slice::<Progress>(body).ok());
    let state = match (&current, &queued, &progress) {
        (None, _, _) => "not_configured",
        (Some(c), Some(q), _) if c != q => "not_queued",
        (Some(_), None, _) => "not_queued",
        (_, _, Some(p)) if Some(&p.generation) != current.as_ref() => "unknown",
        (_, _, Some(p)) if p.state == ProgressState::Finished => "finished",
        (_, _, Some(_)) => "in_progress",
        (_, _, None) => "unknown",
    };
    json!({
        "current_generation": current,
        "last_queued_generation": queued,
        "rescans": ledger.backup_rescans,
        "state": state,
        "updated_ms": progress.as_ref().map(|p| p.updated_ms),
    })
}

/// The GraphQL query for both queues' backlog over the last few minutes, by queue id.
pub fn backlog_query(account: &str, backup: &str, dlq: &str, from: &str) -> Value {
    let query = "query($tag: string, $backup: string, $dlq: string, $from: Time) { viewer { \
        accounts(filter: {accountTag: $tag}) { \
        backup: queueBacklogAdaptiveGroups(limit: 1, filter: {queueId: $backup, datetime_geq: $from}) { avg { messages bytes } } \
        dlq: queueBacklogAdaptiveGroups(limit: 1, filter: {queueId: $dlq, datetime_geq: $from}) { avg { messages bytes } } \
        } } }";
    json!({ "query": query,
        "variables": { "tag": account, "backup": backup, "dlq": dlq, "from": from } })
}

/// One queue's backlog from [`backlog_query`]'s answer, as `{messages, bytes}`; `null` when
/// the answer has none for it.
pub fn backlog_of(answer: &Value, alias: &str) -> Value {
    let groups = &answer["data"]["viewer"]["accounts"][0][alias];
    match groups.as_array().and_then(|g| g.first()) {
        Some(group) => json!({
            "messages": group["avg"]["messages"].as_f64().map(|m| m.round() as u64),
            "bytes": group["avg"]["bytes"].as_f64().map(|b| b.round() as u64),
        }),
        None => json!({ "messages": 0, "bytes": 0 }),
    }
}

/// The consumers as the answer lists them, and the stop a plan would show for them.
pub fn consumers(instance: &Instance, consumers: &[QueueConsumer]) -> Value {
    let name = crate::data_store::store_name(instance);
    let worker = crate::data_store::worker(instance).unwrap_or_else(|| name.clone());
    let queue = datastore::backup_queue(&name);
    let conflict = match consumers {
        [] => Some(format!(
            "no consumer reads backup queue {queue}: plan the instance to configure {worker}"
        )),
        [one] if one.is_worker(&worker) => None,
        many => Some(data_plan::consumer_conflict(&queue, &worker, many)),
    };
    json!({ "expected": worker, "consumers": consumers, "conflict": conflict })
}

fn bad(why: &str) -> Error {
    Error::RustError(why.into())
}

struct Args {
    instance: String,
    cursor: Option<String>,
    limit: u32,
}

fn arguments(args: &Value) -> Result<Args> {
    let args = args
        .as_object()
        .filter(|a| {
            a.keys()
                .all(|k| matches!(k.as_str(), "instance" | "cursor" | "limit"))
        })
        .ok_or_else(|| bad("Supply an instance, and optionally a receipts cursor and limit."))?;
    let instance = args
        .get("instance")
        .and_then(Value::as_str)
        .filter(|i| !i.is_empty())
        .ok_or_else(|| bad("Choose an instance."))?
        .to_string();
    let cursor = match args.get("cursor") {
        None | Some(Value::Null) => None,
        Some(c) => Some(
            c.as_str()
                .filter(|c| !c.is_empty() && c.len() <= 1024)
                .ok_or_else(|| bad("The cursor must be a previous answer's next_cursor."))?
                .to_string(),
        ),
    };
    let limit = match args.get("limit") {
        None => RECEIPTS_DEFAULT,
        Some(l) => l
            .as_u64()
            .filter(|l| (1..=u64::from(RECEIPTS_MAX)).contains(l))
            .ok_or_else(|| bad("The limit must be an integer from 1 to 200."))?
            as u32,
    };
    Ok(Args {
        instance,
        cursor,
        limit,
    })
}

pub(crate) async fn authorized(cx: &Context<'_>, instance: &str) -> Result<Instance> {
    if cx
        .instance
        .is_some_and(|scope| scope.instance() != instance)
    {
        return Err(bad("The Data request belongs to another instance."));
    }
    let person = cx
        .caller
        .and_then(crate::users::person_of)
        .ok_or_else(|| bad("An authorized person is required."))?;
    if !crate::data_browse::allowed(
        &crate::membership::access(cx.env, &person.id).await?,
        instance,
    ) {
        return Err(bad(
            "An explicit instance owner or operator grant is required.",
        ));
    }
    crate::instances::one(cx.env, instance)
        .await?
        .filter(crate::data_store::enabled)
        .ok_or_else(|| bad("The instance has no approved Data store."))
}

/// `data_backup_status`.
pub(crate) async fn status(cx: &Context<'_>, args: &Value) -> Result<Value> {
    let args = arguments(args)?;
    let record = authorized(cx, &args.instance).await?;
    let ledger = crate::instances::ledger(cx.env, &record.id).await?;
    let Some(backup) = crate::data_store::backup(&record) else {
        return Ok(json!({
            "instance": record.id, "configured": false,
            "note": "The record names no B2 backup (data.backup); nothing is copied offsite.",
        }));
    };
    let name = crate::data_store::store_name(&record);
    let mut out = json!({
        "instance": record.id,
        "configured": true,
        "destination": { "bucket": backup.bucket, "region": backup.region, "endpoint": backup.endpoint },
        "queues": {
            "backup": { "name": datastore::backup_queue(&name) },
            "dlq": { "name": datastore::backup_dlq(&name) },
        },
    });
    let mut notes: Vec<String> = Vec::new();
    if record.account == AccountRef::Home {
        out["inventory"] = inventory(&record, &ledger, None);
        notes.push(
            "The home instance's backup queues are read with the home token in its plan, and it keeps no Jobs audit receipts; this answer holds its configuration and ledger only.".into(),
        );
        out["notes"] = json!(notes);
        return Ok(out);
    }
    // A linked or tenant instance: its own link, never a home credential.
    let host = cx.env.var("PLATFORM_HOST")?.to_string();
    let account = crate::linked::account_for(cx.env, &host, &record.id).await?;
    if let AccountRef::Linked { account_id } = &record.account
        && account_id.as_deref() != Some(account.id.as_str())
    {
        return Err(bad("The linked account differs from the approved account."));
    }
    let token = account
        .bearer
        .as_deref()
        .ok_or_else(|| bad("The instance's account is not a linked one."))?;
    let store = crate::secrets::linked_store(&account)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    match crate::instances::data_apply::observe_backup_queues(token, &account.id, &store, &record)
        .await
    {
        Ok(queues) => {
            out["key_set"] = json!(queues.key_set);
            out["queues"]["backup"]["exists"] = json!(queues.backup_id.is_some());
            out["queues"]["dlq"]["exists"] = json!(queues.dlq_id.is_some());
            out["consumers"] = consumers(&record, &queues.consumers);
            if let (Some(b), Some(d)) = (&queues.backup_id, &queues.dlq_id) {
                let now = worker::js_sys::Date::now();
                let from = crate::observability::iso(now - 10.0 * 60_000.0);
                let query = backlog_query(&account.id, b, d, &from);
                match crate::observability::within(crate::observability::graphql(token, &query))
                    .await
                {
                    Ok(answer) => {
                        out["queues"]["backup"]["backlog"] = backlog_of(&answer, "backup");
                        out["queues"]["dlq"]["backlog"] = backlog_of(&answer, "dlq");
                    }
                    Err(_) => notes.push(
                        "The provider did not report the queues' backlog to this link (it needs Account Analytics Read).".into(),
                    ),
                }
            }
        }
        Err(_) => {
            notes.push("The backup queues could not be read with the instance's link.".into())
        }
    }
    let audit =
        crate::data_store::backup_audit_bucket(&record).map(|bucket| pigeon_core::r2::Bucket {
            name: bucket.to_string(),
            jurisdiction: None,
        });
    let progress = match (
        &audit,
        data_plan::backup_generation_at(&record, ledger.backup_rescans),
    ) {
        (Some(bucket), Some(generation)) => {
            pigeon_core::r2::get(&account, bucket, &progress_key(&record.id, &generation))
                .await
                .ok()
                .flatten()
        }
        _ => None,
    };
    out["inventory"] = inventory(&record, &ledger, progress.as_deref());
    match &audit {
        None => notes.push(
            "No Jobs audit bucket is bound to the backup, so there are no receipts to total."
                .into(),
        ),
        Some(bucket) => {
            let (keys, next) = pigeon_core::r2::list_page(
                &account,
                bucket,
                &receipts_prefix(&record.id),
                args.cursor.as_deref(),
                args.limit,
            )
            .await
            .map_err(|_| bad("The Jobs audit receipts could not be listed."))?;
            let mut totals = Totals::default();
            for key in keys
                .iter()
                .filter(|k| k.ends_with(".json") && k.contains("/terminal/"))
            {
                match pigeon_core::r2::get_bounded_with(
                    token,
                    &account.id,
                    bucket,
                    key,
                    RECEIPT_BYTES,
                )
                .await
                {
                    Ok(Some(body)) => totals.add(&record.id, &body),
                    _ => {
                        totals.scanned += 1;
                        totals.unreadable += 1;
                    }
                }
            }
            let receipts = receipts(&totals, next, args.cursor.is_some());
            if receipts["partial"] == true {
                notes.push(PARTIAL.into());
            }
            out["receipts"] = receipts;
        }
    }
    out["notes"] = json!(notes);
    Ok(out)
}
