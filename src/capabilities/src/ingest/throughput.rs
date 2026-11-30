//! Run time from the file count, measured rates and continuations, shared by the three hosts'
//! plans (docs/plans/ingest-throughput.md).

use pigeon_core::r2::{self, Bucket};
use pigeon_ingest::estimate::{self, Estimate, Host, Measured, Throughput};
use pigeon_ingest::manifest::{self, Checkpoint, JobSpec, Resume, RunState};
use serde::Deserialize;
use serde_json::Value;
use worker::{Env, Result};

use super::{UNIQUE_SHARE, bad, now_ms};

/// How many representative earlier runs a plan takes the best measured rate of.
const MEASURE_RUNS: usize = 3;
/// How many of the newest runs on a host a plan looks through for them.
const MEASURE_SCAN: usize = 10;
/// A run with no report whose status is older than this is taken as ended.
const STALE_MS: i64 = 15 * 60_000;

/// Worker threads of a run: IO-bound small objects on a 4-vCPU host.
pub(crate) const THREADS: u32 = 32;

/// Worker threads of a Cloudflare Container run: it reaches B2 and the Data Worker over the
/// internet, so each object waits on more round trips and more of them are kept in flight
/// (docs/plans/ingest-bytes.md). Memory staging is bounded by the runner's budget, not this.
pub(crate) const CLOUDFLARE_THREADS: u32 = 64;

/// Objects in flight assumed for `host` before a run there is measured. DigitalOcean and
/// Scaleway build the runner at the approved commit, so they run the parallel engine. A
/// Cloudflare Container runs the image pinned by hand, which may be an older serial runner, so
/// its estimate assumes one until a run measures it.
pub(crate) fn concurrency(host: Host) -> u32 {
    match host {
        Host::Cloudflare => 1,
        _ => THREADS,
    }
}

/// The `objects` argument: the source's whole object count, from the provider's console.
pub(crate) fn objects_arg(args: &Value) -> Result<Option<u64>> {
    match args.get("objects") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|n| *n > 0)
            .map(Some)
            .ok_or_else(|| bad("objects must be a positive whole number")),
    }
}

/// The estimate for a plan on `host`, preferring `measured`.
pub(crate) fn plan_estimate(
    host: Host,
    bytes: u64,
    objects: u64,
    extrapolated: bool,
    measured: Option<Measured>,
) -> Estimate {
    let throughput = Throughput {
        measured,
        extrapolated,
        ..Throughput::new(host, concurrency(host))
    };
    estimate::estimate_run(host, bytes, objects, UNIQUE_SHARE, &throughput)
}

#[derive(Deserialize)]
struct Counted {
    listed: u64,
    bytes_read: u64,
    /// Listed but not read (docs/plans/ingest-retry.md): not part of a rate.
    #[serde(default)]
    unchanged: u64,
}

impl Counted {
    /// The objects read (or tried): listed less unchanged.
    fn read(&self) -> u64 {
        self.listed.saturating_sub(self.unchanged)
    }
}

#[derive(Deserialize)]
struct Ended {
    state: RunState,
    #[serde(default)]
    dry_run: bool,
    counters: Counted,
    started_ms: i64,
    #[serde(default)]
    finished_ms: Option<i64>,
    #[serde(default)]
    updated_ms: Option<i64>,
    #[serde(default)]
    files_per_s: f64,
    #[serde(default)]
    bytes_per_s: f64,
}

/// The rate of a run from its `job.json` and its `report.json`, else its `status.json`, when the
/// run is representative of a full run ([`estimate::representative`]): pick-ups, unfinished dry
/// runs and small runs measure nothing.
pub fn rate_of(
    run: &str,
    job: Option<&[u8]>,
    report: Option<&[u8]>,
    status: Option<&[u8]>,
) -> Option<Measured> {
    let job = job.and_then(|b| serde_json::from_slice::<JobSpec>(b).ok());
    let picks_up = job.as_ref().is_some_and(JobSpec::picks_up);
    // A continuation's counters carry on from the run it continues: count only this session.
    let base = job
        .as_ref()
        .and_then(|j| j.resume.as_ref())
        .filter(|r| !manifest::is_fenced(r))
        .map_or((0, 0), |r| {
            let c = &r.checkpoint.counters;
            (c.listed.saturating_sub(c.unchanged), c.bytes_read)
        });
    let session = |e: &Ended| {
        (
            e.counters.read().saturating_sub(base.0),
            e.counters.bytes_read.saturating_sub(base.1),
        )
    };
    let sample = if let Some(r) = report.and_then(|b| serde_json::from_slice::<Ended>(b).ok()) {
        let elapsed_ms = r.finished_ms.unwrap_or(r.started_ms) - r.started_ms;
        let (files, bytes) = if r.files_per_s > 0.0 && r.files_per_s.is_finite() {
            // The runner's own session rate, back to counts over its session.
            let secs = elapsed_ms as f64 / 1000.0;
            (
                (r.files_per_s * secs).round() as u64,
                (r.bytes_per_s.max(0.0) * secs).round() as u64,
            )
        } else {
            session(&r)
        };
        estimate::Sample {
            run: run.to_string(),
            picks_up,
            dry_run: r.dry_run,
            finished: r.state == RunState::Done,
            files,
            bytes,
            elapsed_ms,
        }
    } else {
        let s = status.and_then(|b| serde_json::from_slice::<Ended>(b).ok())?;
        let (files, bytes) = session(&s);
        estimate::Sample {
            run: run.to_string(),
            picks_up,
            dry_run: s.dry_run,
            finished: s.state == RunState::Done,
            files,
            bytes,
            elapsed_ms: s.updated_ms.unwrap_or(s.started_ms) - s.started_ms,
        }
    };
    estimate::representative(&sample)
}

/// The measured rate of runs on `host` (`cloudflare`, `digitalocean`, `scaleway`) for
/// `instance`, read from the Data bucket: the fastest of the newest [`MEASURE_RUNS`]
/// representative runs among the last [`MEASURE_SCAN`]. Anything unreadable is skipped.
pub(crate) async fn measured(
    env: &Env,
    account: &pigeon_core::Account,
    bucket: &str,
    instance: &str,
    host: &str,
) -> Option<Measured> {
    let mut records = super::runs(env, instance).await.ok()?;
    records.retain(|r| r.host == host);
    records.reverse();
    let bucket = Bucket {
        name: bucket.to_string(),
        jurisdiction: None,
    };
    let get = |key: String| {
        let bucket = &bucket;
        async move { r2::get(account, bucket, &key).await.ok().flatten() }
    };
    let mut rates = Vec::new();
    for rec in records.into_iter().take(MEASURE_SCAN) {
        let report = get(manifest::report_key(&rec.run)).await;
        let status = if report.is_none() {
            get(manifest::status_key(&rec.run)).await
        } else {
            None
        };
        if report.is_none() && status.is_none() {
            continue;
        }
        let job = get(manifest::job_key(&rec.run)).await;
        if let Some(m) = rate_of(
            &rec.run,
            job.as_deref(),
            report.as_deref(),
            status.as_deref(),
        ) {
            rates.push(m);
            if rates.len() >= MEASURE_RUNS {
                break;
            }
        }
    }
    estimate::best(rates)
}

/// The run time for an estimate on `host`, in minutes, or the given override.
pub(crate) fn deadline(host: Host, estimate: &Estimate, given: Option<u64>) -> Result<u64> {
    estimate::run_minutes(host, estimate, given).map_err(bad)
}

/// A run to continue: its approved job and its checkpoint, read from the Data bucket. Refused for
/// a run of another instance, a finished run, one still running, or one with no checkpoint.
pub(crate) async fn continuation(
    account: &pigeon_core::Account,
    bucket: &str,
    instance: &str,
    prior: &str,
) -> Result<(JobSpec, Resume)> {
    let bucket = Bucket {
        name: bucket.to_string(),
        jurisdiction: None,
    };
    let get = |key: String| {
        let bucket = &bucket;
        async move { r2::get(account, bucket, &key).await }
    };
    let job: JobSpec = match get(manifest::job_key(prior)).await? {
        Some(bytes) => serde_json::from_slice(&bytes)?,
        None => return Err(bad(format!("run `{prior}` has no job.json to continue"))),
    };
    if job.instance != instance || job.run != prior {
        return Err(bad(format!("run `{prior}` belongs to another instance")));
    }
    let ended = match get(manifest::report_key(prior)).await? {
        Some(bytes) => {
            let report: Ended = serde_json::from_slice(&bytes)?;
            if report.state == RunState::Done {
                return Err(bad(format!(
                    "run `{prior}` finished; there is nothing to continue"
                )));
            }
            true
        }
        None => false,
    };
    if !ended {
        let status = get(manifest::status_key(prior)).await?;
        let status: Option<Ended> = status.and_then(|b| serde_json::from_slice(&b).ok());
        let quiet = status.as_ref().is_none_or(|s| {
            s.state != RunState::Done && s.updated_ms.unwrap_or(s.started_ms) < now_ms() - STALE_MS
        });
        if !quiet {
            return Err(bad(format!(
                "run `{prior}` is still running or finished; continue it once it has stopped"
            )));
        }
    }
    let checkpoint: Checkpoint = match get(manifest::checkpoint_key(prior)).await? {
        Some(bytes) => serde_json::from_slice(&bytes)?,
        None => {
            return Err(bad(format!(
                "run `{prior}` wrote no checkpoint; plan a new run instead"
            )));
        }
    };
    // A checkpoint inside the first listed object (an archive split across parts) is a place to
    // continue from: the continuation records that object again whole.
    if checkpoint.after_key.is_none() && checkpoint.inside.is_none() {
        return Err(bad(format!(
            "run `{prior}`'s checkpoint is empty; plan a new run instead"
        )));
    }
    let resume = Resume {
        run: prior.to_string(),
        checkpoint,
    };
    Ok((job, resume))
}

/// What `only: "too_large"` picks up from an ended live run `prior`
/// (docs/plans/multipart-enable.md, "Picking up skipped files").
pub struct TooLarge {
    pub job: JobSpec,
    /// The size over which `prior` skipped objects: the new run takes only those.
    pub over: u64,
    /// How many it skipped (the report's flag count), and the bytes of those it listed.
    pub count: u64,
    pub listed: u64,
    pub listed_bytes: u64,
}

/// What a pick-up takes from the run it continues: the `only` argument.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Only {
    /// The objects that failed in the run's chain (docs/plans/ingest-retry.md).
    pub failed: bool,
    /// The objects the run skipped as too large (docs/plans/multipart-enable.md).
    pub too_large: bool,
}

impl Only {
    /// Whether this is a pick-up at all.
    pub fn any(self) -> bool {
        self.failed || self.too_large
    }
}

/// The `only` argument: `"failed"`, `"too_large"` or a list of them; nothing when absent.
pub fn only_arg(args: &Value) -> Result<Only> {
    let refuse = || {
        bad("only takes \"failed\", \"too_large\" or both in a list, with continue naming the run")
    };
    let names: Vec<&Value> = match args.get("only") {
        None | Some(Value::Null) => return Ok(Only::default()),
        Some(Value::Array(list)) if !list.is_empty() => list.iter().collect(),
        Some(one @ Value::String(_)) => vec![one],
        Some(_) => return Err(refuse()),
    };
    let mut only = Only::default();
    for name in names {
        match name.as_str() {
            Some("failed") => only.failed = true,
            Some("too_large") => only.too_large = true,
            _ => return Err(refuse()),
        }
    }
    Ok(only)
}

/// The `revalidate` argument: read and hash every object, even those the index knows unchanged.
pub(crate) fn revalidate_arg(args: &Value) -> Result<bool> {
    match args.get("revalidate") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(bad("revalidate must be true or false")),
    }
}

/// Most runs a failed-only pick-up reads back through a chain of continuations.
const MAX_CHAIN: usize = 64;
/// Most manifest parts read of one run (5,000 lines each).
const MAX_PARTS: u64 = 2_000;
/// Manifest parts fetched at once.
const PART_FETCHES: usize = 4;

/// What `only: "failed"` picks up from an ended run and the runs it continues
/// (docs/plans/ingest-retry.md).
pub struct FailedPick {
    /// The named run's job: the pick-up keeps its source and settings.
    pub job: JobSpec,
    /// The runs read, oldest first.
    pub runs: Vec<String>,
    /// The keys this pick-up takes (sorted, at most [`pigeon_ingest::pickup::MAX_KEYS`]).
    pub keys: Vec<String>,
    /// Every key still failed, of which `keys` are the first.
    pub total: usize,
    /// The listed bytes of `keys`, and the largest of them.
    pub bytes: u64,
    pub largest: u64,
}

/// Whether `run` has ended: it wrote its report, or its status went quiet.
async fn ended(account: &pigeon_core::Account, bucket: &Bucket, run: &str) -> Result<bool> {
    if r2::get(account, bucket, &manifest::report_key(run))
        .await?
        .is_some()
    {
        return Ok(true);
    }
    let status = r2::get(account, bucket, &manifest::status_key(run)).await?;
    let status: Option<Ended> = status.and_then(|b| serde_json::from_slice(&b).ok());
    Ok(status.as_ref().is_none_or(|s| {
        s.state == RunState::Done || s.updated_ms.unwrap_or(s.started_ms) < now_ms() - STALE_MS
    }))
}

/// Appends the runs of `run`'s chain to `order`, oldest first: the run it continues (and that
/// one's, and so on) before it, and a sharded run's shards (each with its own chain) for it.
fn chain<'b>(
    env: &'b Env,
    account: &'b pigeon_core::Account,
    bucket: &'b Bucket,
    instance: &'b str,
    run: String,
    order: &'b mut Vec<String>,
) -> futures_util::future::LocalBoxFuture<'b, Result<()>> {
    use futures_util::FutureExt;
    async move {
        if order.contains(&run) {
            return Ok(());
        }
        if order.len() >= MAX_CHAIN {
            return Err(bad(format!(
                "the chain of runs is longer than {MAX_CHAIN}; pick up a later run"
            )));
        }
        if let Some(parts) = super::backblaze::shard_runs(env, instance, &run).await? {
            for part in parts {
                chain(env, account, bucket, instance, part, &mut *order).await?;
            }
        }
        if let Some(bytes) = r2::get(account, bucket, &manifest::job_key(&run)).await? {
            let job: JobSpec = serde_json::from_slice(&bytes)?;
            if job.instance != instance || job.run != run {
                return Err(bad(format!("run `{run}` belongs to another instance")));
            }
            if let Some(prev) = job.resume.as_ref().map(|r| r.run.clone()) {
                chain(env, account, bucket, instance, prev, &mut *order).await?;
            }
        }
        if !order.contains(&run) {
            order.push(run);
        }
        Ok(())
    }
    .boxed_local()
}

/// Feeds every manifest part of `run` to `tally`, in order, a few fetched at once.
async fn feed(
    account: &pigeon_core::Account,
    bucket: &Bucket,
    run: &str,
    tally: &mut pigeon_ingest::pickup::Failed,
) -> Result<()> {
    let mut seq = 0u64;
    'parts: while seq < MAX_PARTS {
        let keys: Vec<String> = (seq..seq + PART_FETCHES as u64)
            .map(|s| manifest::part_key(run, s))
            .collect();
        let got =
            futures_util::future::join_all(keys.iter().map(|k| r2::get(account, bucket, k))).await;
        for part in got {
            match part? {
                Some(bytes) => tally.part(&String::from_utf8_lossy(&bytes)),
                None => break 'parts,
            }
            seq += 1;
        }
    }
    tally.end_run();
    Ok(())
}

/// The objects still failed after run `prior` and every run of its chain: failed in some run and
/// not taken without failure by a later one. A sharded run's shards are read too. `prior` (or
/// each of its shards) must have ended.
pub(crate) async fn failed(
    env: &Env,
    account: &pigeon_core::Account,
    bucket: &str,
    instance: &str,
    prior: &str,
) -> Result<FailedPick> {
    let bucket = Bucket {
        name: bucket.to_string(),
        jurisdiction: None,
    };
    let job: JobSpec = match r2::get(account, &bucket, &manifest::job_key(prior)).await? {
        Some(bytes) => serde_json::from_slice(&bytes)?,
        None => return Err(bad(format!("run `{prior}` has no job.json"))),
    };
    if job.instance != instance || job.run != prior {
        return Err(bad(format!("run `{prior}` belongs to another instance")));
    }
    let heads = super::backblaze::shard_runs(env, instance, prior)
        .await?
        .unwrap_or_else(|| vec![prior.to_string()]);
    for head in &heads {
        if !ended(account, &bucket, head).await? {
            return Err(bad(format!(
                "run `{head}` is still running; pick up its failed files once it has stopped"
            )));
        }
    }
    let mut order = Vec::new();
    chain(
        env,
        account,
        &bucket,
        instance,
        prior.to_string(),
        &mut order,
    )
    .await?;
    let mut tally = pigeon_ingest::pickup::Failed::new();
    for run in &order {
        feed(account, &bucket, run, &mut tally).await?;
    }
    let total = tally.keys().len();
    if total == 0 {
        return Err(bad(format!(
            "no object failed in run `{prior}` or the runs it continues ({}) that a later run did not take",
            order.join(", ")
        )));
    }
    let (keys, bytes) = pigeon_ingest::pickup::chosen(tally.keys());
    let largest = keys
        .iter()
        .filter_map(|k| tally.keys().get(k))
        .copied()
        .max()
        .unwrap_or(0);
    Ok(FailedPick {
        job,
        runs: order,
        keys,
        total,
        bytes,
        largest,
    })
}

/// The too-large objects of run `prior`, from its job and report: the run must belong to
/// `instance`, have ended, and have been live with a size limit.
pub fn too_large_of(prior: &JobSpec, report: &Value, instance: &str) -> Result<TooLarge> {
    if prior.instance != instance {
        return Err(bad(format!(
            "run `{}` belongs to another instance",
            prior.run
        )));
    }
    if report.is_null() {
        return Err(bad(format!(
            "run `{}` has not finished: pick up its skipped files once it has a report",
            prior.run
        )));
    }
    let over = match (prior.dry_run, prior.skip_over) {
        (false, Some(over)) => over,
        _ => {
            return Err(bad(format!(
                "run `{}` skipped nothing for size: only too_large needs a live run that did",
                prior.run
            )));
        }
    };
    let count = report["flags"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|f| f[0] == "too_large")
        .and_then(|f| f[1].as_u64())
        .unwrap_or(0);
    let lines = report["too_large"].as_array().cloned().unwrap_or_default();
    let listed_bytes = lines
        .iter()
        .map(|l| l["origin"]["listed_size"].as_u64().unwrap_or(0))
        .fold(0u64, u64::saturating_add);
    let listed = lines.len() as u64;
    if count.max(listed) == 0 {
        return Err(bad(format!(
            "run `{}` skipped no objects as too large",
            prior.run
        )));
    }
    Ok(TooLarge {
        job: prior.clone(),
        over,
        count: count.max(listed),
        listed,
        listed_bytes,
    })
}

/// Reads run `prior`'s job and report from the instance's Data bucket for [`too_large_of`].
pub(crate) async fn too_large(
    account: &pigeon_core::Account,
    bucket: &str,
    instance: &str,
    prior: &str,
) -> Result<TooLarge> {
    let bucket = Bucket {
        name: bucket.to_string(),
        jurisdiction: None,
    };
    let job: JobSpec = match r2::get(account, &bucket, &manifest::job_key(prior)).await? {
        Some(bytes) => serde_json::from_slice(&bytes)?,
        None => return Err(bad(format!("run `{prior}` has no job.json"))),
    };
    if job.run != prior {
        return Err(bad(format!("run `{prior}` has another run's job")));
    }
    let report: Value = match r2::get(account, &bucket, &manifest::report_key(prior)).await? {
        Some(bytes) => serde_json::from_slice(&bytes)?,
        None => Value::Null,
    };
    too_large_of(&job, &report, instance)
}

/// The `max_live_bytes` argument: the live cap for this run (default 10 GB), shown in the
/// approval the person signs.
pub(crate) fn live_cap(args: &Value) -> Result<u64> {
    use pigeon_ingest::managed_destination::{LIVE_CAP_BYTES, LIVE_CAP_MAX};
    match args.get("max_live_bytes") {
        None | Some(Value::Null) => Ok(LIVE_CAP_BYTES),
        Some(value) => value
            .as_u64()
            .filter(|n| (1..=LIVE_CAP_MAX).contains(n))
            .ok_or_else(|| bad(format!("max_live_bytes must be from 1 to {LIVE_CAP_MAX}"))),
    }
}

/// The shared live guard for a managed run, from a first listing page.
pub(crate) fn live(
    args: &Value,
    dry_run: bool,
    listing: &pigeon_core::s3::Listing,
    multipart: bool,
) -> Result<std::result::Result<pigeon_ingest::managed_destination::Live, String>> {
    let sampled = listing
        .objects
        .iter()
        .fold(0u64, |sum, o| sum.saturating_add(o.size));
    let largest = listing.objects.iter().map(|o| o.size).max().unwrap_or(0);
    Ok(pigeon_ingest::managed_destination::live_guard(
        dry_run,
        listing.next.is_some(),
        args["size_bytes"].as_u64(),
        sampled,
        largest,
        multipart,
        live_cap(args)?,
    ))
}

/// The plan line for the expected time.
pub(crate) fn time_line(estimate: &Estimate) -> String {
    format!(
        "Expected {:.1} to {:.1} hours ({}-bound, {:.1} files a second, {} confidence); the runner stops itself before its deadline and the run can then be continued.",
        estimate.hours_low,
        estimate.hours_high,
        estimate.bound,
        estimate.files_per_s,
        estimate.confidence
    )
}

/// The plan line for a continuation.
pub(crate) fn continue_line(resume: &Resume) -> String {
    format!(
        "Continue run {} after key {:?} ({} objects already listed); a new run id, the same source and prefix.",
        resume.run,
        resume.checkpoint.after_key.as_deref().unwrap_or(""),
        resume.checkpoint.counters.listed
    )
}
