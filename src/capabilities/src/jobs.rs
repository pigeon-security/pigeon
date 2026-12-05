//! Jobs: one read of everything an instance ran on temporary compute (docs/plans/jobs-unified.md).
//! Data-ingest runs (copy, dry run, continuation, large-file and failed-file pick-ups, on a
//! Cloudflare Container, a DigitalOcean Droplet or a Scaleway Instance) and the DigitalOcean
//! runner checks, each through an adapter from its own records. Nothing is migrated.
//!
//! The adapters, grouping and filters are pure and tested by the smoke suite; [`list`] and
//! [`get`] gather the records (the Directory, and the run documents in the instance's Data
//! bucket) and never write.

use pigeon_core::r2::{self, Bucket};
use pigeon_ingest::manifest::{self, Counters, RunState, Status};
use pigeon_ingest::timing::{StageTime, Timings};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::{Env, Error, Result};

use crate::catalogue;
use crate::digitalocean::health;
use crate::ingest::{self, Ingest, RunRecord};
use crate::instances::record::Instance;
use crate::instances::tools::Registration;
use crate::jobs_audit::ExportStatus;
use crate::users::directory;

pub const LIST: &str = "jobs_list";
pub const GET: &str = "jobs_get";
/// How many of the newest runs a list reads the run documents of.
pub const ENRICHED: usize = 40;
/// The Cloudflare Container rate the managed runs are estimated at (USD an hour).
const CONTAINER_USD_HOUR: f64 = 0.40;
/// R2 Class A (writes, lists) and Class B (reads, heads) operations, USD each.
const CLASS_A_USD: f64 = 4.5e-6;
const CLASS_B_USD: f64 = 0.36e-6;
/// How long a run with no status or terminal record may wait past its deadline before it reads
/// as gone.
const GONE_AFTER_MS: i64 = 3_600_000;

/// The registrations of the two reads. Their only argument besides `instance` are the filters.
pub const TOOLS: [Registration; 2] = [
    Registration {
        name: LIST,
        description: None,
        arguments: &["kind", "provider", "state", "since"],
    },
    Registration {
        name: GET,
        description: None,
        arguments: &["id"],
    },
];

/// Whether the `jobs` capability itself is enabled: it then owns the view and the reads.
pub fn owned(record: &Instance) -> bool {
    catalogue::hosted_enabled(record, catalogue::JOBS)
}

/// What a job is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Copy,
    DryRun,
    Continuation,
    TooLargePickup,
    FailedPickup,
    RunnerCheck,
}

/// A job's state, the same for every producer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Queued,
    Running,
    CleaningUp,
    Done,
    Failed,
    Stopped,
    Gone,
}

impl State {
    /// Queued, running or cleaning up: not ended.
    pub fn active(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::CleaningUp)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Running => "Running",
            Self::CleaningUp => "Cleaning up",
            Self::Done => "Done",
            Self::Failed => "Failed",
            Self::Stopped => "Stopped",
            Self::Gone => "Gone",
        }
    }
}

/// How far an ingest run got. `percent` only once the whole listing is known.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub files_done: u64,
    pub files_listed: u64,
    pub bytes_done: u64,
    pub bytes_listed: u64,
    pub listing_complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<u8>,
}

impl Progress {
    fn from_counters(c: &Counters, listing_complete: bool) -> Self {
        let mut p = Self {
            files_done: c.files,
            files_listed: c.listed,
            bytes_done: c
                .uploaded_bytes
                .saturating_add(c.duplicate_bytes)
                .saturating_add(c.would_upload_bytes)
                .saturating_add(c.unchanged_bytes),
            bytes_listed: c.listed_bytes,
            listing_complete,
            percent: None,
        };
        p.settle();
        p
    }

    fn settle(&mut self) {
        self.percent = (self.listing_complete && self.files_listed > 0).then(|| {
            (self.files_done.min(self.files_listed) * 100 / self.files_listed).min(100) as u8
        });
    }
}

/// One row of Jobs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub kind: Kind,
    pub dry_run: bool,
    /// The run a continuation or pick-up follows.
    pub continues: Option<String>,
    /// `cloudflare`, `digitalocean` or `scaleway`.
    pub provider: String,
    /// `container`, `droplet` or `instance`.
    pub machine: String,
    pub region: Option<String>,
    /// The source bucket and prefix, or `runner check`.
    pub subject: String,
    pub state: State,
    /// The state in words, such as `Stopped (cap)`.
    pub label: String,
    pub provider_state: Option<String>,
    /// The recorded outcome, as its producer names it.
    pub outcome: Option<String>,
    pub progress: Option<Progress>,
    pub estimated_usd: Option<f64>,
    pub audit_status: Option<ExportStatus>,
    pub started_ms: i64,
    pub ended_ms: Option<i64>,
    /// The commit the runner was built from.
    pub revision: Option<String>,
    /// The shard runs of a sharded run, folded into it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shards: Vec<String>,
    /// The sharded run this shard belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

/// A run's recorded end.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ended {
    /// `succeeded`, `failed`, `cancelled`, `timed_out` or `stopped_at_cap`.
    pub outcome: String,
    pub finished_ms: Option<i64>,
    pub counters: Option<Counters>,
}

/// What an ingest run's producer and documents say about it, besides its [`RunRecord`].
#[derive(Clone, Debug, Default)]
pub struct IngestFacts {
    /// Its `job.json`.
    pub job: Option<Value>,
    /// Its `status.json`.
    pub status: Option<Status>,
    pub terminal: Option<Ended>,
    pub deadline_ms: Option<i64>,
    /// A person asked to stop it.
    pub stop_requested: bool,
    pub audit_status: Option<ExportStatus>,
    pub shards: Vec<String>,
    pub parent: Option<String>,
    /// The approved bucket connection it reads through.
    pub connection: Option<String>,
    /// A DigitalOcean run's lifecycle stage.
    pub stage: Option<String>,
    pub estimated_usd: Option<f64>,
    /// Containers it runs in (its shards), for the estimate.
    pub containers: u32,
    /// Pigeon tracks its compute (a managed run), so a status that ended waits for cleanup.
    pub managed: bool,
}

/// Whether a run that ended `cancelled` stopped itself at its cap: nobody asked it to stop,
/// and it ended within the runner's stop margin (five minutes or a tenth of its time, whichever
/// is less, plus three minutes to report) of its deadline. Pure.
pub fn capped(started_ms: i64, deadline_ms: i64, finished_ms: i64, requested: bool) -> bool {
    let total = deadline_ms.saturating_sub(started_ms).max(0);
    let margin = (total / 10).min(5 * 60_000) + 3 * 60_000;
    !requested && finished_ms >= deadline_ms.saturating_sub(margin)
}

fn kind_of(job: Option<&Value>, dry_run: bool) -> (Kind, Option<String>) {
    let Some(job) = job else {
        return (if dry_run { Kind::DryRun } else { Kind::Copy }, None);
    };
    let continues = job["resume"]["run"].as_str().map(str::to_string);
    let failed_only = job["only_failed"] == true
        || job["only"] == "failed"
        || job.get("retry_of").is_some_and(|v| !v.is_null())
        || job.get("only_keys").is_some_and(|v| !v.is_null());
    let kind = if job.get("only_over").is_some_and(|v| !v.is_null()) {
        Kind::TooLargePickup
    } else if failed_only {
        Kind::FailedPickup
    } else if dry_run {
        Kind::DryRun
    } else if continues.is_some() {
        Kind::Continuation
    } else {
        Kind::Copy
    };
    (kind, continues)
}

fn machine(provider: &str) -> &'static str {
    match provider {
        "cloudflare" => "container",
        "digitalocean" => "droplet",
        "scaleway" => "instance",
        _ => "machine",
    }
}

/// An ingest run as a row. Pure.
pub fn from_ingest(rec: &RunRecord, f: &IngestFacts, now_ms: i64) -> Job {
    let (kind, continues) = kind_of(f.job.as_ref(), rec.dry_run);
    let prefix = f
        .job
        .as_ref()
        .and_then(|j| j["source"]["prefix"].as_str())
        .unwrap_or("");
    let subject = match (rec.bucket.as_str(), prefix) {
        ("", _) => "—".to_string(),
        (bucket, "") => bucket.to_string(),
        (bucket, prefix) => format!("{bucket}/{prefix}"),
    };
    let status_state = f.status.as_ref().map(|s| s.state);
    let ended_state = |outcome: &str| match outcome {
        "succeeded" => State::Done,
        "cancelled" | "timed_out" | "stopped_at_cap" => State::Stopped,
        _ => State::Failed,
    };
    let past_deadline = f
        .deadline_ms
        .is_some_and(|deadline| now_ms > deadline + GONE_AFTER_MS);
    let stage = f.stage.as_deref();
    let cleaning = stage.is_some_and(|s| s.starts_with("cleanup"));
    let mut state = match (&f.terminal, stage, status_state) {
        (Some(_), Some(_), _) if cleaning => State::CleaningUp,
        (Some(end), _, _) => ended_state(&end.outcome),
        (None, Some(s), _) if s.starts_with("queue") || s.starts_with("find") => State::Queued,
        (None, Some(_), _) if cleaning => State::CleaningUp,
        (None, Some("done"), _) => State::Gone,
        (None, _, Some(RunState::Starting)) => State::Queued,
        (None, _, Some(RunState::Listing | RunState::Running)) => State::Running,
        (None, _, Some(ended)) if f.managed => {
            if past_deadline {
                match ended {
                    RunState::Done => State::Done,
                    RunState::Failed => State::Failed,
                    _ => State::Stopped,
                }
            } else {
                State::CleaningUp
            }
        }
        (None, _, Some(RunState::Done)) => State::Done,
        (None, _, Some(RunState::Failed)) => State::Failed,
        (None, _, Some(_)) => State::Stopped,
        (None, Some(_), None) => State::Running,
        (None, None, None) if rec.vm_deleted || past_deadline => State::Gone,
        (None, None, None) => State::Queued,
    };
    if state == State::Running && past_deadline {
        state = State::Gone;
    }
    let label = match (&f.terminal, state) {
        (Some(end), State::Stopped) => match end.outcome.as_str() {
            "stopped_at_cap" => "Stopped (cap)".to_string(),
            "timed_out" => "Stopped (deadline)".to_string(),
            _ if matches!((f.deadline_ms, end.finished_ms), (Some(d), Some(fin))
                if capped(rec.started_ms, d, fin, f.stop_requested)) =>
            {
                "Stopped (cap)".to_string()
            }
            _ => "Stopped".to_string(),
        },
        _ => state.label().to_string(),
    };
    let listing_complete = state == State::Done
        || f.status
            .as_ref()
            .is_some_and(|s| s.eta_s.is_some() || s.state == RunState::Done)
        || f.terminal
            .as_ref()
            .is_some_and(|e| e.outcome == "succeeded");
    let counters = f
        .terminal
        .as_ref()
        .and_then(|e| e.counters.as_ref())
        .or(f.status.as_ref().map(|s| &s.counters));
    let progress = counters.map(|c| Progress::from_counters(c, listing_complete));
    let ended_ms = f.terminal.as_ref().and_then(|e| e.finished_ms).or_else(|| {
        f.status
            .as_ref()
            .filter(|s| {
                !matches!(
                    s.state,
                    RunState::Starting | RunState::Listing | RunState::Running
                )
            })
            .map(|s| s.updated_ms)
    });
    let estimated_usd = f.estimated_usd.or_else(|| {
        (rec.host == "cloudflare" && f.managed).then(|| {
            let end = ended_ms.unwrap_or(now_ms).max(rec.started_ms);
            let hours = (end - rec.started_ms) as f64 / 3_600_000.0;
            let c = counters.cloned().unwrap_or_default();
            hours * CONTAINER_USD_HOUR * f64::from(f.containers.max(1))
                + (c.uploaded as f64 + (c.listed / 1000) as f64) * CLASS_A_USD
                + c.files as f64 * CLASS_B_USD
        })
    });
    Job {
        id: rec.run.clone(),
        kind,
        dry_run: rec.dry_run,
        continues,
        provider: rec.host.clone(),
        machine: machine(&rec.host).into(),
        region: Some(rec.region.clone()).filter(|r| !r.is_empty()),
        subject,
        state,
        label,
        provider_state: f.stage.clone(),
        outcome: f.terminal.as_ref().map(|e| e.outcome.clone()),
        progress,
        estimated_usd,
        audit_status: f.audit_status,
        started_ms: rec.started_ms,
        ended_ms: ended_ms.filter(|_| !state.active()),
        revision: Some(rec.commit.clone()).filter(|c| !c.is_empty()),
        shards: f.shards.clone(),
        parent: f.parent.clone(),
    }
}

/// A runner check (a `digitalocean.health.history` row) as a row. Pure.
pub fn from_health(row: &Value) -> Option<Job> {
    let id = row["id"].as_str()?.to_string();
    let health = row["health"].as_str().unwrap_or("pending");
    let state = match row["state"].as_str()? {
        "creating" => State::Queued,
        "waiting" => State::Running,
        "cleanup" => State::CleaningUp,
        "rejected" => State::Failed,
        _ => match health {
            "passed" => State::Done,
            "failed" => State::Failed,
            "cancelled" => State::Stopped,
            _ => State::Gone,
        },
    };
    let audit_status = serde_json::from_value(row["audit_status"].clone()).ok();
    Some(Job {
        id,
        kind: Kind::RunnerCheck,
        dry_run: false,
        continues: None,
        provider: "digitalocean".into(),
        machine: "droplet".into(),
        region: Some(pigeon_cloud::digitalocean_droplet::REGION.into()),
        subject: "runner check".into(),
        state,
        label: state.label().into(),
        provider_state: row["provider_state"].as_str().map(str::to_string),
        outcome: Some(health.to_string()),
        progress: None,
        estimated_usd: row["estimated_usd"].as_f64(),
        audit_status,
        started_ms: row["started_ms"].as_i64().unwrap_or_default(),
        ended_ms: row["finished_ms"].as_i64(),
        revision: None,
        shards: Vec::new(),
        parent: None,
    })
}

/// The ingest runs once each, by run id: a run the run index and a producer both list (a
/// DigitalOcean run) keeps the later, fuller one. Order is kept. Pure.
pub fn dedupe<T>(runs: Vec<(RunRecord, T)>) -> Vec<(RunRecord, T)> {
    let mut out: Vec<(RunRecord, T)> = Vec::new();
    for (rec, facts) in runs {
        if let Some(i) = out.iter().position(|(r, _)| r.run == rec.run) {
            out[i] = (rec, facts);
        } else {
            out.push((rec, facts));
        }
    }
    out
}

/// Folds each shard row into its sharded run: the run's progress is its shards' sum while it
/// has none of its own, its estimate their sum, and it runs while any of them does. Shard rows
/// whose run is not listed stay. Pure.
pub fn group(rows: Vec<Job>) -> Vec<Job> {
    let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
    let (shards, mut out): (Vec<Job>, Vec<Job>) = rows
        .into_iter()
        .partition(|r| r.parent.as_ref().is_some_and(|p| ids.contains(p)));
    for parent in out.iter_mut().filter(|r| !r.shards.is_empty()) {
        let mine: Vec<&Job> = shards
            .iter()
            .filter(|s| s.parent.as_deref() == Some(parent.id.as_str()))
            .collect();
        if mine.is_empty() {
            continue;
        }
        if parent.progress.is_none() {
            let mut sum = Progress {
                listing_complete: mine.len() == parent.shards.len(),
                ..Progress::default()
            };
            for p in mine.iter().filter_map(|s| s.progress.as_ref()) {
                sum.files_done += p.files_done;
                sum.files_listed += p.files_listed;
                sum.bytes_done += p.bytes_done;
                sum.bytes_listed += p.bytes_listed;
                sum.listing_complete &= p.listing_complete;
            }
            if mine.iter().all(|s| s.progress.is_none()) {
                sum.listing_complete = false;
            }
            sum.settle();
            parent.progress = Some(sum);
        }
        if parent.state.active() || parent.state == State::Gone {
            let any = |st: State| mine.iter().any(|s| s.state == st);
            let next = if any(State::Running) {
                Some(State::Running)
            } else if any(State::Queued) {
                Some(State::Queued)
            } else if any(State::CleaningUp) {
                Some(State::CleaningUp)
            } else {
                None
            };
            if let Some(next) = next {
                parent.state = next;
                parent.label = next.label().into();
                parent.ended_ms = None;
            }
        }
        let costs: Vec<f64> = mine.iter().filter_map(|s| s.estimated_usd).collect();
        if !costs.is_empty() {
            parent.estimated_usd = Some(costs.iter().sum());
        }
    }
    out
}

/// The filters of `jobs_list`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Filter {
    kinds: Option<Vec<Kind>>,
    provider: Option<String>,
    state: Option<String>,
}

impl Filter {
    /// `args`' filters, checked. `kind`: a kind, or `copy` (with continuations), `pickup` (both
    /// pick-ups), `check`; `provider`: a provider; `state`: a state, `active` or `ended`. `all`
    /// or `any` is no filter. Pure.
    pub fn from_args(args: &Value) -> std::result::Result<Self, String> {
        let word = |k: &str| -> std::result::Result<Option<String>, String> {
            match args.get(k) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) if s == "all" || s == "any" || s.is_empty() => Ok(None),
                Some(Value::String(s)) => Ok(Some(s.clone())),
                Some(_) => Err(format!("`{k}` must be text")),
            }
        };
        let kinds = match word("kind")?.as_deref() {
            None => None,
            Some("copy") => Some(vec![Kind::Copy, Kind::Continuation]),
            Some("pickup") => Some(vec![Kind::TooLargePickup, Kind::FailedPickup]),
            Some("check") => Some(vec![Kind::RunnerCheck]),
            Some(other) => Some(vec![
                serde_json::from_value(json!(other)).map_err(|_| {
                    format!("unknown kind `{other}`: copy, dry_run, continuation, pickup, too_large_pickup, failed_pickup or runner_check")
                })?,
            ]),
        };
        let provider = word("provider")?;
        if let Some(p) = provider.as_deref()
            && !matches!(p, "cloudflare" | "digitalocean" | "scaleway")
        {
            return Err(format!(
                "unknown provider `{p}`: cloudflare, digitalocean or scaleway"
            ));
        }
        let state = word("state")?;
        if let Some(s) = state.as_deref()
            && !matches!(s, "active" | "ended")
            && serde_json::from_value::<State>(json!(s)).is_err()
        {
            return Err(format!("unknown state `{s}`"));
        }
        Ok(Self {
            kinds,
            provider,
            state,
        })
    }

    /// Whether `job` passes. Pure.
    pub fn keeps(&self, job: &Job) -> bool {
        self.kinds.as_ref().is_none_or(|k| k.contains(&job.kind))
            && self.provider.as_ref().is_none_or(|p| *p == job.provider)
            && self.state.as_deref().is_none_or(|s| match s {
                "active" => job.state.active(),
                "ended" => !job.state.active(),
                s => serde_json::from_value::<State>(json!(s)).ok() == Some(job.state),
            })
    }
}

/// The longest a job can have run, in milliseconds: every producer caps a run at a day; the
/// second day covers cleanup and a late status.
pub const LONGEST_MS: i64 = 2 * 86_400_000;

/// `jobs_list`'s `since`: a time in ms since the epoch, or absent. Pure.
pub fn since_arg(args: &Value) -> std::result::Result<Option<i64>, String> {
    match args.get("since") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .filter(|ms| *ms >= 0)
            .map(Some)
            .ok_or_else(|| "`since` is a time in ms since the epoch".to_string()),
    }
}

/// Whether a job started at `started_ms` may have run at or after `since`: it started at most
/// [`LONGEST_MS`] before it. Every job without `since`. Pure.
pub fn reaches(started_ms: i64, since: Option<i64>) -> bool {
    since.is_none_or(|s| started_ms >= s.saturating_sub(LONGEST_MS))
}

/// Every row, newest first, sharded runs folded, then filtered. Pure.
pub fn assemble(
    health: &[Value],
    runs: &[(RunRecord, IngestFacts)],
    filter: &Filter,
    now_ms: i64,
) -> Vec<Job> {
    let mut rows: Vec<Job> = runs
        .iter()
        .map(|(rec, f)| from_ingest(rec, f, now_ms))
        .collect();
    rows.extend(health.iter().filter_map(from_health));
    let mut rows = group(rows);
    rows.retain(|r| filter.keeps(r));
    rows.sort_by_key(|a| std::cmp::Reverse(a.started_ms));
    rows
}

/// A stage's name in words; `source` names where the run reads from.
fn stage_label(stage: &str, source: &str) -> String {
    match stage {
        "list" => "Listing".into(),
        "source_open" => format!("Open at {source}"),
        "source_read" => format!("Read from {source}"),
        "spool_write" => "Spool".into(),
        "hash" => "Hash".into(),
        "lookup" => "Exists check".into(),
        "upload" => "Upload".into(),
        "control" => "Control writes".into(),
        "archive_walk" => "Unpack archives".into(),
        other => other.replace('_', " "),
    }
}

/// A run's worker stages, slowest first, with each one's share of the slowest. Pure.
pub fn stages(t: &Timings, source: &str) -> Value {
    let all: [(&str, &StageTime); 9] = [
        ("list", &t.list),
        ("source_open", &t.source_open),
        ("source_read", &t.source_read),
        ("spool_write", &t.spool_write),
        ("hash", &t.hash),
        ("lookup", &t.lookup),
        ("upload", &t.upload),
        ("control", &t.control),
        ("archive_walk", &t.archive_walk),
    ];
    let mut rows: Vec<&(&str, &StageTime)> = all.iter().filter(|(_, s)| s.ms > 0).collect();
    rows.sort_by_key(|a| std::cmp::Reverse(a.1.ms));
    let top = rows.first().map_or(1, |(_, s)| s.ms.max(1));
    let list: Vec<Value> = rows
        .iter()
        .enumerate()
        .map(|(i, (name, s))| {
            json!({
                "stage": name, "label": stage_label(name, source), "ms": s.ms,
                "share": s.ms as f64 / top as f64, "count": s.count, "bytes": s.bytes,
                "p50_ms": s.p50_ms, "p95_ms": s.p95_ms,
                "slowest": i == 0 || t.bottleneck == *name,
            })
        })
        .collect();
    json!({
        "workers": t.threads, "busy_share": t.worker_busy_share, "elapsed_ms": t.elapsed_ms,
        "bottleneck": t.bottleneck, "stages": list,
        "head_blocked_ms": t.head_blocked.ms, "window_full_ms": t.window_full.ms,
        "large_in_flight_max": t.large_in_flight_max, "parts_in_flight_max": t.parts_in_flight_max,
        "backlog_max": t.backlog_max,
        "archive_wait_ms": t.archive_wait.ms, "members_in_flight_max": t.members_in_flight_max,
    })
}

/// Where a run reads from, in a word, from its source account (`backblaze:…` is B2).
fn source_word(rec: &RunRecord) -> &'static str {
    match rec.source.split(':').next().unwrap_or("") {
        "backblaze" => "B2",
        "digitalocean" => "Spaces",
        "scaleway" => "Scaleway",
        _ => "source",
    }
}

/// The detail of one ingest run: its row, what it did (from its report, else its counters),
/// its stage timings, and the plans a person could ask for next. Pure.
pub fn ingest_detail(
    job: &Job,
    rec: &RunRecord,
    f: &IngestFacts,
    report: Option<&Value>,
    timings: Option<&Timings>,
    failed_pickup: bool,
) -> Value {
    let counters: Option<Counters> = report
        .and_then(|r| serde_json::from_value(r["counters"].clone()).ok())
        .or_else(|| f.terminal.as_ref().and_then(|e| e.counters.clone()))
        .or_else(|| f.status.as_ref().map(|s| s.counters.clone()));
    let too_large = report.map_or(0, |r| {
        r["flags"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|pair| pair[0] == "too_large")
            .and_then(|pair| pair[1].as_u64())
            .unwrap_or_else(|| r["too_large"].as_array().map_or(0, |l| l.len() as u64))
    });
    let failed = counters.as_ref().map_or(0, |c| c.failed);
    let budget_spent = report.is_some_and(|r| r["budget_spent"] == true);
    let ended = matches!(job.state, State::Done | State::Failed | State::Stopped);
    let managed_b2 = job.provider == "cloudflare" && f.connection.is_some();
    let whole = job.shards.is_empty();
    let size_bytes = job
        .progress
        .as_ref()
        .filter(|p| p.listing_complete && p.bytes_listed > 0)
        .map(|p| p.bytes_listed);
    let actions = json!({
        "connection": f.connection,
        "size_bytes": size_bytes,
        "continue": managed_b2 && whole && matches!(job.state, State::Failed | State::Stopped),
        "too_large": if managed_b2 && ended && !job.dry_run { too_large } else { 0 },
        "failed": if managed_b2 && ended && !job.dry_run && failed_pickup { failed } else { 0 },
    });
    let label = if budget_spent && job.state == State::Stopped {
        "Stopped (cap)".to_string()
    } else {
        job.label.clone()
    };
    let mut row = serde_json::to_value(job).unwrap_or_default();
    row["label"] = json!(label);
    json!({
        "job": row,
        "run": counters.map(|c| json!({
            "files_listed": c.listed, "files_done": c.files, "bytes_listed": c.listed_bytes,
            "bytes_read": c.bytes_read, "uploaded": c.uploaded, "uploaded_bytes": c.uploaded_bytes,
            "would_upload": c.would_upload, "would_upload_bytes": c.would_upload_bytes,
            "duplicates": c.duplicates, "duplicate_bytes": c.duplicate_bytes,
            "too_large": too_large, "failed": c.failed, "conflicts": c.conflicts,
            "skipped": c.skipped, "unchanged": c.unchanged, "unchanged_bytes": c.unchanged_bytes,
            "budget_spent": budget_spent,
        })),
        "continues": job.continues,
        "timings": timings.map(|t| stages(t, source_word(rec))),
        "actions": actions,
        "deadline_ms": f.deadline_ms,
        "last_error": f.status.as_ref().and_then(|s| s.last_error.clone()),
        // What the runner is doing now and when its status was last written
        // (docs/plans/ingest-stall.md): alive while a giant file holds the counters still.
        "activity": f.status.as_ref().and_then(|s| s.activity.clone()),
        "status_updated_ms": f.status.as_ref().map(|s| s.updated_ms),
        "log": f.status.as_ref().map(|s| s.log.clone()).unwrap_or_default(),
    })
}

/// The detail of one runner check: its row, events, provider state and error. Pure.
pub fn health_detail(row: &Value) -> Option<Value> {
    let job = from_health(row)?;
    Some(json!({
        "job": job,
        "events": row["events"].as_array().cloned().unwrap_or_default(),
        "stage": row["stage"],
        "provider_observed_ms": row["provider_observed_ms"],
        "deadline_ms": row["deadline_ms"],
        "error": row["error"],
    }))
}

// ---- Gathering: read-only, from the Directory and the instance's Data bucket. ----

fn bad(why: impl Into<String>) -> Error {
    Error::RustError(why.into())
}

fn now_ms() -> i64 {
    worker::js_sys::Date::now() as i64
}

/// Whether the instance runs runner checks that Jobs reads.
fn has_checks(record: &Instance) -> bool {
    owned(record) || health::enabled(record)
}

async fn health_rows(env: &Env, record: &Instance) -> Result<Vec<Value>> {
    if !has_checks(record) {
        return Ok(Vec::new());
    }
    let answer = directory(
        env,
        "digitalocean.health.history",
        json!({"instance": record.id}),
    )
    .await?;
    Ok(answer["jobs"].as_array().cloned().unwrap_or_default())
}

async fn document<T: serde::de::DeserializeOwned>(
    account: &pigeon_core::Account,
    bucket: &Bucket,
    key: &str,
) -> Option<T> {
    r2::get(account, bucket, key)
        .await
        .ok()
        .flatten()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

fn bucket_of(rec: &RunRecord) -> Option<Bucket> {
    rec.destination.as_ref().map(|d| Bucket {
        name: d.bucket.clone(),
        jurisdiction: None,
    })
}

async fn registered_ingest(
    env: &Env,
    instance: &str,
    since: Option<i64>,
) -> Result<Vec<(RunRecord, IngestFacts)>> {
    use pigeon_core::fanout::{READS, bounded};
    let id = instance;
    let (records, droplets) =
        futures_util::future::join(ingest::runs(env, id), ingest::digitalocean::facts(env, id))
            .await;
    let records: Vec<RunRecord> = records?
        .into_iter()
        .filter(|r| reaches(r.started_ms, since))
        .collect();
    let with_facts = bounded(records, READS, |rec| async move {
        let mut f = IngestFacts::default();
        if rec.host == "cloudflare" {
            ingest::backblaze::facts(env, id, &rec.run, &mut f).await?;
        }
        if let Some(lifecycle) = &rec.scaleway {
            lifecycle.facts(&mut f);
        }
        Ok::<_, Error>((rec, f))
    })
    .await;
    let mut runs: Vec<(RunRecord, IngestFacts)> = Vec::new();
    for run in with_facts {
        runs.push(run?);
    }
    runs.extend(
        droplets?
            .into_iter()
            .filter(|(r, _)| reaches(r.started_ms, since)),
    );
    Ok(dedupe(runs))
}

/// Checks for active ingest immediately before maintenance writes. This reads
/// producer records and status documents without reconciling or deleting compute.
pub(crate) async fn require_ingest_quiescent(
    env: &Env,
    instance: &Instance,
    account: &pigeon_core::Account,
) -> Result<()> {
    use pigeon_core::fanout::{READS, bounded};
    let runs = registered_ingest(env, &instance.id, None).await?;
    let now = worker::Date::now().as_millis() as i64;
    let active = bounded(runs, READS, |(rec, mut facts)| async move {
        if facts.terminal.is_none()
            && !rec.vm_deleted
            && let Some(bucket) = bucket_of(&rec)
            && let Some(bytes) = r2::get(account, &bucket, &manifest::status_key(&rec.run)).await?
        {
            let status: Status = serde_json::from_slice(&bytes)?;
            if status.run != rec.run {
                return Err(Error::RustError(format!(
                    "ingest status does not match run {}",
                    rec.run
                )));
            }
            facts.status = Some(status);
        }
        let state = from_ingest(&rec, &facts, now).state;
        Ok::<_, Error>(state.active().then_some(rec.run))
    })
    .await;
    for run in active {
        if let Some(run) = run? {
            return Err(Error::RustError(format!(
                "Data catalog maintenance needs idle ingest. Run {run} is still active."
            )));
        }
    }
    Ok(())
}

/// The instance's ingest runs that reach `since` ([`reaches`]) with their facts; the run
/// documents read for `wanted` (all the newest [`ENRICHED`] when `None`) and their shards.
///
/// The run records, the DigitalOcean runs and the linked account are read together; each
/// record's managed facts, then the run documents, a few at a time
/// ([`pigeon_core::fanout::READS`]): one Directory or R2 round trip each, which one after
/// another took longer than the console waits for an instance with tens of runs.
async fn ingest_runs(
    cap: &Ingest,
    env: &Env,
    record: &Instance,
    wanted: Option<&str>,
    since: Option<i64>,
) -> Result<(Vec<(RunRecord, IngestFacts)>, Option<pigeon_core::Account>)> {
    use pigeon_core::fanout::{READS, bounded};
    if !record.capabilities.contains_key(ingest::NAME) {
        return Ok((Vec::new(), None));
    }
    let (runs, account) = futures_util::future::join(
        registered_ingest(env, &record.id, since),
        cap.linked_account(env, record),
    )
    .await;
    let mut runs = runs?;
    let account = account.ok();
    let Some(link) = account.as_ref() else {
        return Ok((runs, None));
    };
    let mut order: Vec<usize> = (0..runs.len()).collect();
    order.sort_by(|a, b| runs[*b].0.started_ms.cmp(&runs[*a].0.started_ms));
    let mut chosen: Vec<String> = match wanted {
        Some(one) => vec![one.to_string()],
        None => order
            .iter()
            .filter(|i| runs[**i].1.parent.is_none())
            .take(ENRICHED)
            .map(|i| runs[*i].0.run.clone())
            .collect(),
    };
    let shards: Vec<String> = runs
        .iter()
        .filter(|(r, _)| chosen.contains(&r.run))
        .flat_map(|(_, f)| f.shards.clone())
        .collect();
    chosen.extend(shards);
    let reads: Vec<(String, bool, Bucket)> = runs
        .iter()
        .filter(|(r, _)| chosen.contains(&r.run))
        .filter_map(|(r, f)| bucket_of(r).map(|b| (r.run.clone(), f.job.is_none(), b)))
        .collect();
    // A run's two documents are read together; runs a few at a time.
    let read = bounded(reads, READS / 2, |(run, need_job, bucket)| async move {
        let job = async {
            if need_job {
                document::<Value>(link, &bucket, &manifest::job_key(&run)).await
            } else {
                None
            }
        };
        let status_key = manifest::status_key(&run);
        let status = document::<Status>(link, &bucket, &status_key);
        let (job, status) = futures_util::future::join(job, status).await;
        (run, job, status)
    })
    .await;
    for (run, job, status) in read {
        if let Some((_, f)) = runs.iter_mut().find(|(r, _)| r.run == run) {
            if job.is_some() {
                f.job = job;
            }
            f.status = status.filter(|s| s.run == run);
        }
    }
    Ok((runs, account))
}

/// Refuses unless `tool` is available on the instance's approved record, as the instance
/// endpoint binds it; answers the record.
async fn approved(env: &Env, tool: &str, args: &Value) -> Result<Instance> {
    let id = args["instance"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| bad("`instance` is required"))?;
    let record = crate::instances::one(env, id).await?;
    crate::instances::tools::bind_global(id, record.as_ref(), tool, args).map_err(bad)?;
    record.ok_or_else(|| bad("there is no approved instance"))
}

/// `jobs_list`: every job of the instance (with `since`, those that reach it), newest first,
/// filtered. The runner checks and the ingest runs are read together.
pub(crate) async fn list(cap: &Ingest, env: &Env, args: &Value) -> Result<Value> {
    let record = approved(env, LIST, args).await?;
    let filter = Filter::from_args(args).map_err(bad)?;
    let since = since_arg(args).map_err(bad)?;
    let (health, runs) = futures_util::future::join(
        health_rows(env, &record),
        ingest_runs(cap, env, &record, None, since),
    )
    .await;
    let mut health = health?;
    health.retain(|h| reaches(h["started_ms"].as_i64().unwrap_or_default(), since));
    let (runs, _) = runs?;
    let jobs = assemble(&health, &runs, &filter, now_ms());
    Ok(json!({ "instance": record.id, "jobs": jobs }))
}

/// `jobs_get`: one job's detail.
pub(crate) async fn get(cap: &Ingest, env: &Env, args: &Value) -> Result<Value> {
    let record = approved(env, GET, args).await?;
    let id = args["id"]
        .as_str()
        .filter(|id| (1..=96).contains(&id.len()))
        .ok_or_else(|| bad("`id` is a job id"))?;
    let health = health_rows(env, &record).await?;
    if let Some(row) = health.iter().find(|r| r["id"] == id) {
        return health_detail(row).ok_or_else(|| bad("the runner check could not be read"));
    }
    let (runs, account) = ingest_runs(cap, env, &record, Some(id), None).await?;
    let now = now_ms();
    let Some((rec, f)) = runs.iter().find(|(r, _)| r.run == id) else {
        return Err(bad(format!("no job `{id}` on this instance")));
    };
    let job = assemble(&[], &runs, &Filter::default(), now)
        .into_iter()
        .find(|j| j.id == id)
        .unwrap_or_else(|| from_ingest(rec, f, now));
    let bucket = bucket_of(rec);
    let mut report: Option<Value> = None;
    let mut timings: Option<Timings> = None;
    if let (Some(link), Some(bucket)) = (account.as_ref(), bucket.as_ref()) {
        if f.shards.is_empty() {
            report = document(link, bucket, &manifest::report_key(id)).await;
        } else {
            let mut all = Vec::new();
            for part in &f.shards {
                match document::<manifest::Report>(link, bucket, &manifest::report_key(part)).await
                {
                    Some(r) => all.push(r),
                    None => break,
                }
            }
            if all.len() == f.shards.len() {
                report = serde_json::to_value(pigeon_ingest::shard::combined_report(id, &all)).ok();
            }
        }
        timings = report
            .as_ref()
            .and_then(|r| serde_json::from_value(r["timings"].clone()).ok())
            .or_else(|| f.status.as_ref().and_then(|s| s.timings.clone()));
        if timings.is_none() && !f.shards.is_empty() {
            for (_, shard) in runs.iter().filter(|(r, _)| f.shards.contains(&r.run)) {
                if let Some(t) = shard.status.as_ref().and_then(|s| s.timings.as_ref()) {
                    match timings.as_mut() {
                        Some(all) => all.merge(t),
                        None => timings = Some(t.clone()),
                    }
                }
            }
        }
    }
    let failed_pickup =
        ingest::throughput::only_arg(&json!({ "only": "failed" })).is_ok_and(|only| only.failed);
    let mut detail = ingest_detail(
        &job,
        rec,
        f,
        report.as_ref(),
        timings.as_ref(),
        failed_pickup,
    );
    if !f.shards.is_empty() {
        detail["shards"] = json!(
            runs.iter()
                .filter(|(r, _)| f.shards.contains(&r.run))
                .map(|(r, sf)| from_ingest(r, sf, now))
                .collect::<Vec<_>>()
        );
    }
    Ok(detail)
}
