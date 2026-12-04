//! Passkey approval, bootstrap, and scheduled cleanup for a Spaces data ingest.

use pigeon_cloud::{
    digitalocean_compute::{Command, Lookup},
    digitalocean_ingest as provider,
    digitalocean_spaces::Binding,
    transport::FetchTransport,
};
use pigeon_core::{
    approval::{Kind, payload_digest},
    approval_grant::IngestFacts,
    oauth, r2, s3,
    sign::hex,
    webauthn,
};
use pigeon_ingest::{
    archive::Limits,
    audit::{Cleanup, PipelineCounts, PipelineKind, PipelineOutcome, PipelineTerminal},
    estimate::{self, Host},
    manifest::{self, DestSpec, JobSpec, ReopenKeptArchives, Report, RunState, SourceSpec, Status},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use worker::{Env, Method, Request, Response, Result};

use super::{KEPT_MS, KIND, RunRecord, bad, hosts, secret_value, setting, unready};
use super::{connections, managed_destination, throughput};
use crate::{
    Context, data_store,
    digitalocean::{compute, health, spaces, team},
    instances::{self, record::Instance},
    jobs_audit::{self, ExportStatus},
    users::directory,
};

pub const BOOT_PATH: &str = "/internal/data-ingest/digitalocean-bootstrap";
const BOOTSTRAP: &str = include_str!("digitalocean/bootstrap.sh");
const ADAPTER: &str = "digitalocean";
const PREFIX: &str = "do-ingest-run:";
const MINUTE_MS: u64 = 60_000;
const VOLUME_RATE_USD_GIB_MONTH: f64 = 0.1;
/// The default size's rate, as plans before `size` priced it.
const DROPLET_RATE_USD_HOUR: f64 = 0.071;
/// Room a local-scratch Droplet keeps on its own disk for the system, Docker and the runner's
/// build, beyond the scratch.
pub const LOCAL_RESERVE_GIB: u64 = 40;
/// How long a runner's terminal `status.json` may stand without its `report.json` before the
/// run ends on the status alone.
pub const REPORT_GRACE_MS: u64 = 3 * MINUTE_MS;

/// Where a run's scratch (`/spool`) lives.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scratch {
    /// A block-storage volume created for the run and attached to its Droplet.
    #[default]
    Volume,
    /// A directory on the Droplet's own disk: no volume.
    Local,
}

impl Scratch {
    fn is_volume(&self) -> bool {
        *self == Self::Volume
    }

    fn word(self) -> &'static str {
        match self {
            Self::Volume => "volume",
            Self::Local => "local",
        }
    }
}

/// The Droplet size a plan chose other than the default, as DigitalOcean's size list showed it
/// when the plan was made.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Chosen {
    pub slug: String,
    pub vcpus: u64,
    pub memory_mib: u64,
    pub disk_gb: u64,
    pub usd_hourly: f64,
}

/// The scratch a size's own disk can hold beside the system, Docker and the runner's build:
/// DigitalOcean lists disk in GB, the filesystem keeps about 5% of it, and
/// [`LOCAL_RESERVE_GIB`] stays free.
pub fn local_scratch_gib(size: &provider::Size) -> u64 {
    ((u64::from(size.disk_gb) * 1_000_000_000 / 100 * 95) >> 30).saturating_sub(LOCAL_RESERVE_GIB)
}

/// A plan's size and scratch, from its arguments `size`, `scratch` and `scratch_gib`.
#[derive(Debug)]
pub struct Sizing {
    pub size: &'static provider::Size,
    pub scratch: Scratch,
    pub scratch_gib: u16,
    /// The bytes the runner may spool: on a volume, 80% of it (filesystem overhead); on the
    /// local disk, exactly the scratch reserved.
    pub spool_bytes: u64,
}

/// Reads `size` (one of [`provider::SIZES`], default [`provider::SIZE`]), `scratch` (`volume` or
/// `local`) and `scratch_gib` (8 to 1024, default 32). A size other than the default whose
/// disk holds the scratch puts it there unless `scratch` says `volume`; the default keeps a
/// volume unless `scratch` says `local`. Local scratch that does not fit is refused.
pub fn sizing(args: &Value) -> Result<Sizing> {
    let given = |field: &str| args.get(field).filter(|value| !value.is_null());
    let size = match given("size") {
        None => provider::size(provider::SIZE).ok_or_else(|| bad("no default size"))?,
        Some(value) => value.as_str().and_then(provider::size).ok_or_else(|| {
            let known: Vec<&str> = provider::SIZES.iter().map(|size| size.slug).collect();
            bad(format!("size must be one of {}", known.join(", ")))
        })?,
    };
    let scratch_gib = range(args, "scratch_gib", 32, 8, 1024)?;
    let room = local_scratch_gib(size);
    let fits = u64::from(scratch_gib) <= room;
    let scratch = match given("scratch").map(Value::as_str) {
        None if size.slug != provider::SIZE && fits => Scratch::Local,
        None | Some(Some("volume")) => Scratch::Volume,
        Some(Some("local")) if fits => Scratch::Local,
        Some(Some("local")) => {
            return Err(bad(format!(
                "scratch_gib {scratch_gib} does not fit on the local disk of {}: at most {room} GiB",
                size.slug
            )));
        }
        Some(_) => return Err(bad("scratch must be \"volume\" or \"local\"")),
    };
    let spool_bytes = match scratch {
        Scratch::Volume => volume_bytes(scratch_gib),
        Scratch::Local => u64::from(scratch_gib) << 30,
    };
    Ok(Sizing {
        size,
        scratch,
        scratch_gib,
        spool_bytes,
    })
}

/// Checks DigitalOcean's own listing of a size against the allow-list: listed, available in
/// the run's region, and with the CPUs, memory and disk the plan counts on.
pub fn listed_size(
    size: &provider::Size,
    offered: Option<&provider::Offered>,
) -> std::result::Result<Chosen, String> {
    let Some(offered) = offered else {
        return Err(format!(
            "DigitalOcean's size list does not have {}.",
            size.slug
        ));
    };
    if !offered.available || !offered.in_region {
        return Err(format!(
            "DigitalOcean does not offer {} in the run's region now.",
            size.slug
        ));
    }
    if offered.disk_gb < u64::from(size.disk_gb)
        || offered.vcpus != u64::from(size.vcpus)
        || offered.memory_mib != u64::from(size.memory_mib)
        || !(offered.usd_hourly > 0.0 && offered.usd_hourly < 5.0)
    {
        return Err(format!(
            "DigitalOcean lists {} differently than Pigeon expects; it was not offered.",
            size.slug
        ));
    }
    Ok(Chosen {
        slug: size.slug.into(),
        vcpus: offered.vcpus,
        memory_mib: offered.memory_mib,
        disk_gb: offered.disk_gb,
        usd_hourly: offered.usd_hourly,
    })
}

/// The stage after the run's Droplet is created or found: its volume, or, with local scratch,
/// straight to running.
pub fn after_droplet(scratch: Scratch) -> Stage {
    match scratch {
        Scratch::Volume => Stage::QueueVolume,
        Scratch::Local => Stage::Running,
    }
}

/// What the runner's own records say of a running run.
#[derive(Debug)]
pub enum Runner {
    /// No terminal record: the run goes on.
    Healthy,
    /// The runner's status is terminal (since `since_ms`) and no report has come yet.
    Ending { since_ms: u64 },
    /// The run ends, with the runner's counters and its error, if any.
    Ended {
        outcome: PipelineOutcome,
        counts: PipelineCounts,
        error: Option<String>,
    },
}

fn terminal_state(state: RunState) -> bool {
    matches!(state, RunState::Done | RunState::Failed | RunState::Stopped)
}

/// Reads a running run's report and status. A terminal report ends the run as before. A
/// terminal status with no report ends it as failed once [`REPORT_GRACE_MS`] has passed since
/// `ending_ms` (when the status was first seen terminal), with the status's counters and its
/// `last_error`. Anything else, a running status or none, never ends it: its deadline does.
pub fn runner(
    run: &str,
    dry_run: bool,
    report: Option<&Report>,
    status: Option<&Status>,
    ending_ms: Option<u64>,
    time: u64,
) -> Runner {
    let status = status.filter(|s| s.run == run && s.dry_run == dry_run);
    let error = |s: Option<&Status>| {
        s.and_then(|s| s.last_error.as_deref())
            .map(|e| printable(&format!("The runner failed: {e}")))
    };
    if let Some(report) = report.filter(|r| r.run == run && r.dry_run == dry_run) {
        let outcome = match report.state {
            RunState::Done => Some(PipelineOutcome::Succeeded),
            RunState::Failed => Some(PipelineOutcome::Failed),
            // A person's stop is recorded by `cancel` before the report; a stopped
            // report on its own is the runner stopping at its cap.
            RunState::Stopped => Some(PipelineOutcome::StoppedAtCap),
            _ => None,
        };
        if let Some(outcome) = outcome {
            return Runner::Ended {
                outcome,
                counts: counts(&report.counters),
                error: if report.state == RunState::Failed {
                    error(status)
                } else {
                    None
                },
            };
        }
    }
    let Some(status) = status.filter(|s| terminal_state(s.state)) else {
        return Runner::Healthy;
    };
    let since_ms = ending_ms.unwrap_or(time);
    if time.saturating_sub(since_ms) < REPORT_GRACE_MS {
        return Runner::Ending { since_ms };
    }
    let state = serde_json::to_value(status.state)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    Runner::Ended {
        outcome: PipelineOutcome::Failed,
        counts: counts(&status.counters),
        error: error(Some(status)).or_else(|| {
            Some(format!(
                "The runner ended ({state}) without writing its report."
            ))
        }),
    }
}

/// Text a run may show: printable ASCII, at most 300 bytes.
fn printable(text: &str) -> String {
    let mut text: String = text
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                ' '
            }
        })
        .collect();
    text.truncate(300);
    text
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Planned {
    adapter: String,
    job: JobSpec,
    account: String,
    team: String,
    revision: u64,
    audit_bucket: String,
    volume_gib: u16,
    spool_bytes: u64,
    max_minutes: u16,
    bootstrap: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    connection: Option<connections::Pin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination: Option<managed_destination::Reviewed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compute: Option<compute::Broker>,
    /// The Droplet size, when not the default [`provider::SIZE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size: Option<Chosen>,
    /// Where scratch lives; a volume in plans made before local scratch.
    #[serde(default, skip_serializing_if = "Scratch::is_volume")]
    scratch: Scratch,
    /// The live cap a live run was planned under (`max_live_bytes`, default 10 GB); None for a
    /// dry run and for plans made before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_live_bytes: Option<u64>,
}

impl Planned {
    fn size_slug(&self) -> &str {
        self.size.as_ref().map_or(provider::SIZE, |size| &size.slug)
    }

    fn usd_hourly(&self) -> f64 {
        self.size
            .as_ref()
            .map_or(DROPLET_RATE_USD_HOUR, |size| size.usd_hourly)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    // The Droplet comes first: a team with no Droplet may not create a volume.
    QueueDroplet,
    FindDroplet,
    QueueVolume,
    FindVolume,
    AttachVolume,
    Running,
    CleanupDroplet,
    CleanupVolume,
    Done,
}

#[derive(Clone, Deserialize, Serialize)]
struct Run {
    plan: Planned,
    approval: String,
    credential: Option<health::Credential>,
    started_ms: u64,
    deadline_ms: u64,
    next_ms: u64,
    lease_until_ms: u64,
    stage: Stage,
    volume: Option<String>,
    droplet: Option<u64>,
    // An uncertain create is reconciled and never repeated.
    volume_attempt_ms: Option<u64>,
    droplet_attempt_ms: Option<u64>,
    volume_deleted_ms: Option<u64>,
    droplet_deleted_ms: Option<u64>,
    boot_hash: Option<String>,
    outcome: Option<PipelineOutcome>,
    counts: Option<PipelineCounts>,
    terminal: Option<PipelineTerminal>,
    audit: ExportStatus,
    retrying: bool,
    /// Why DigitalOcean refused a create (its HTTP status), when one did; shown as the run's
    /// `last_error` so a failed launch says why instead of only "failed".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused: Option<String>,
    /// Attach requests DigitalOcean refused; a few are tolerated while an attach settles.
    #[serde(default, skip_serializing_if = "is_zero")]
    attach_refusals: u8,
    /// Why the last scheduled step failed and will be retried, cut short; shown as the run's
    /// `last_error` while it retries, so a stalled run says why. Cleared by a step that works.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_error: Option<String>,
    /// When the runner's status was first seen terminal with no report yet ([`runner`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runner_ending_ms: Option<u64>,
    /// Why the runner ended the run without a successful report, from its own status: shown
    /// as the run's `last_error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runner_error: Option<String>,
}

/// A step's error as the run may show it: printable ASCII, at most 300 bytes.
fn shown_error(error: &worker::Error) -> String {
    printable(&error.to_string())
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(n: &u8) -> bool {
    *n == 0
}

/// Refused attach requests tolerated before the run fails with the provider's reason.
const ATTACH_REFUSALS: u8 = 3;

enum Computer {
    Owned(compute::Broker),
    Legacy(String),
}

impl Computer {
    async fn for_run(env: &Env, job: &Run) -> Result<Self> {
        match (&job.plan.compute, &job.credential) {
            (Some(broker), None) => Ok(Self::Owned(broker.clone())),
            (None, Some(credential)) => Ok(Self::Legacy(
                health::open(env, &job.plan.job.instance, credential).await?,
            )),
            _ => Err(bad(
                "The run has no unique DigitalOcean compute credential.",
            )),
        }
    }

    async fn call<T: serde::de::DeserializeOwned>(
        &self,
        env: &Env,
        instance: &str,
        command: Command,
        legacy: impl AsyncFnOnce(&str) -> Result<T>,
    ) -> Result<T> {
        match self {
            Self::Owned(broker) => broker.command(env, instance, command).await,
            Self::Legacy(token) => legacy(token).await,
        }
    }
}

fn now() -> u64 {
    worker::Date::now().as_millis()
}

fn key(run: &str) -> String {
    format!("{PREFIX}{run}")
}

fn valid_run_id(run: &str) -> bool {
    run.len() == 32 && run.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The hash a plan records of everything that shapes its Droplet's bootstrap: the script, the
/// size, the image, the volume filesystem and where scratch lives. A plan whose hash differs
/// (made before a change to any of them) does not start, and fails before its Droplet.
pub fn bootstrap_policy(size: &str, scratch: Scratch) -> String {
    oauth::hash(&format!(
        "{BOOTSTRAP}\0{size}\0{}\0{}\0scratch={}",
        provider::IMAGE,
        provider::VOLUME_FILESYSTEM,
        scratch.word(),
    ))
}

fn plan_policy(plan: &Planned) -> String {
    bootstrap_policy(plan.size_slug(), plan.scratch)
}

/// Most source keys in one DigitalOcean job. Bound their encoded size too: the signed
/// source grant and the Droplet's INGEST_JOB environment variable both carry the list.
pub const MAX_KEYS: usize = 1000;
const MAX_KEYS_JSON: usize = 12 * 1024;

/// The sorted, distinct object keys of an exact-key job, including one being continued.
pub fn key_scope(
    args: &Value,
    prefix: &str,
    prior: Option<&JobSpec>,
) -> Result<Option<Vec<String>>> {
    use pigeon_ingest::source_credentials::scoped_key_refusal;
    let mut keys = match args.get("keys") {
        Some(value) => {
            let items = value
                .as_array()
                .filter(|items| (1..=MAX_KEYS).contains(&items.len()))
                .ok_or_else(|| bad("keys must be an array of 1 to 1000 object keys"))?;
            if ["prefix", "continue", "only"]
                .iter()
                .any(|field| args.get(field).is_some())
            {
                return Err(bad("keys cannot be combined with prefix, continue or only"));
            }
            items
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| bad("keys must contain only strings"))
                })
                .collect::<Result<Vec<_>>>()?
        }
        None => match prior.and_then(|p| p.keys.clone()) {
            Some(keys) if args.get("prefix").is_none() => keys,
            Some(_) => return Err(bad("a continuation keeps the exact key list; omit prefix")),
            None => return Ok(None),
        },
    };
    if prior.is_some_and(|job| job.only_keys.is_some() || job.only_over.is_some()) {
        return Err(bad("an exact key run cannot be combined with only"));
    }
    if !(1..=MAX_KEYS).contains(&keys.len()) || serde_json::to_vec(&keys)?.len() > MAX_KEYS_JSON {
        return Err(bad(
            "the key list may hold at most 1000 keys and 12 KiB of compact JSON",
        ));
    }
    if keys.iter().any(|k| scoped_key_refusal(prefix, k).is_some()) {
        return Err(bad(
            "each key must be a readable object key within the approved Spaces prefix",
        ));
    }
    keys.sort_unstable();
    if keys.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(bad("keys must be distinct"));
    }
    Ok(Some(keys))
}

/// Bytes, object count and estimate basis. An exact-key HEAD set is never extrapolated.
pub fn sample_size(
    listing: &s3::Listing,
    args: &Value,
    key_count: Option<usize>,
) -> Result<(u64, u64, bool, Value)> {
    let count = listing.objects.len() as u64;
    let bytes = listing
        .objects
        .iter()
        .try_fold(0_u64, |n, row| n.checked_add(row.size))
        .ok_or_else(|| bad("source byte count overflow"))?;
    if let Some(n) = key_count {
        if n < listing.objects.len() || listing.next.is_some() {
            return Err(bad("incomplete or invalid exact-key HEAD results"));
        }
        for (arg, actual) in [("objects", count), ("size_bytes", bytes)] {
            if args.get(arg).is_some_and(|v| v.as_u64() != Some(actual)) {
                return Err(bad(format!(
                    "{arg} differs from the exact key measurements; omit it"
                )));
            }
        }
        return Ok((
            bytes,
            count,
            false,
            json!({"keys":n,"objects":count,"bytes":bytes,"missing_keys":n - listing.objects.len(),"first_page_only":false}),
        ));
    }
    let (total, objects, extrapolated) = estimate::totals(
        count,
        bytes,
        listing.next.is_some(),
        args["size_bytes"].as_u64(),
        throughput::objects_arg(args)?,
    );
    Ok((
        total,
        objects,
        extrapolated,
        json!({"objects":count,"bytes":bytes,"first_page_only":listing.next.is_some()}),
    ))
}

fn range(args: &Value, field: &str, default: u16, minimum: u16, maximum: u16) -> Result<u16> {
    match args.get(field) {
        None => Ok(default),
        Some(value) => value
            .as_u64()
            .and_then(|value| u16::try_from(value).ok())
            .filter(|value| (minimum..=maximum).contains(value))
            .ok_or_else(|| {
                bad(format!(
                    "{field} must be an integer from {minimum} to {maximum}"
                ))
            }),
    }
}

fn source_binding<'a>(record: &'a Instance, pin: Option<&connections::Pin>) -> Result<&'a Binding> {
    if let Some(pin) = pin {
        let connections::Binding::DigitalOcean(binding) = connections::binding(record, &pin.name)?
        else {
            return Err(bad("the approved connection is not DigitalOcean Spaces"));
        };
        return Ok(binding);
    }
    spaces::binding(record).ok_or_else(|| bad("The Spaces binding changed."))
}

async fn source_keys(
    env: &Env,
    record: &Instance,
    pin: Option<&connections::Pin>,
) -> Result<s3::Keys> {
    if let Some(pin) = pin {
        return connections::open_pinned(env, record, pin).await;
    }
    spaces::open_keys(record, env, source_binding(record, None)?).await
}

fn bound(record: &Instance, plan: &Planned) -> bool {
    let Ok(binding) = source_binding(record, plan.connection.as_ref()) else {
        return false;
    };
    let job = &plan.job;
    let stable_source = plan.connection.as_ref().map_or_else(
        || "digitalocean:instance".to_string(),
        |pin| format!("digitalocean:{}", pin.name),
    );
    super::data_enabled(record)
        && super::linked_id(record).as_deref() == Some(plan.account.as_str())
        && team(record) == Some(plan.team.as_str())
        && jobs_audit::configured_bucket(record) == Some(plan.audit_bucket.as_str())
        && job.instance == record.id
        && job.dest.bucket == data_store::store_name(record)
        && job.dest.endpoint == hosts::r2_endpoint(&plan.account)
        && matches!(&job.source, SourceSpec::S3 { account, endpoint, region, bucket, prefix }
            if account == &stable_source
                && endpoint == &format!("https://{}.digitaloceanspaces.com", binding.region)
                && region == &binding.region
                && bucket == &binding.bucket
                && spaces::allows_prefix(&binding.prefix, prefix))
}

/// What a DigitalOcean `ingest_run` approval's payload commits to, for a delegation grant's
/// closed-world match (docs/plans/approval-delegation.md). The payload must be exactly what
/// this version plans: unknown fields anywhere in it are refused, as is any payload that does
/// not serialize back to itself.
///
/// `usd_bound` is what the plan's estimate calls `compute_and_volume_at_deadline_usd`: the
/// Droplet's hourly rate for `max_minutes`, and the volume's for as long when scratch is a
/// volume. `archive_inflated_gib` and `archive_member_gib` are the job's `max_total_bytes` and
/// `max_member_bytes` in GiB, None when they are what `plan` makes by default for the scratch;
/// `skip_over` is the job's; `scratch_gib` is the volume's size, None for local scratch.
/// `extras` is set when the plan reaches outside the delegable shape:
/// - no exact key list (a prefix listing);
/// - `only_over` or `only_keys` (a pick-up of only large objects or of failed keys);
/// - `shard` (one shard of a sharded run);
/// - `revalidate` (rereads unchanged objects);
/// - `transform_links` (named or kept from a continued run);
/// - `fingerprints`;
/// - archive limits other than the defaults, apart from the inflation limits, which are
///   reported (an `archive_depth` override, or other entry or ratio limits), or an inflation
///   limit that is not a whole number of GiB;
/// - a Droplet size other than the default, or scratch on the Droplet's own disk;
/// - no named connection, or no managed destination grant bounding the writes.
pub fn delegation_facts(payload: &Value) -> std::result::Result<IngestFacts, String> {
    let planned: Planned = serde_json::from_value(payload.clone())
        .map_err(|error| format!("not a DigitalOcean ingest plan: {error}"))?;
    if serde_json::to_value(&planned).ok().as_ref() != Some(payload) {
        return Err("the ingest plan holds fields this version does not plan".into());
    }
    if planned.adapter != ADAPTER {
        return Err(format!(
            "the plan's adapter is {}, not {ADAPTER}",
            planned.adapter
        ));
    }
    let job = &planned.job;
    let minutes_ms = u64::from(planned.max_minutes) * MINUTE_MS;
    let volume_ms = if planned.scratch.is_volume() {
        minutes_ms
    } else {
        0
    };
    let usd_bound = estimated_cost(
        planned.usd_hourly(),
        minutes_ms,
        volume_ms,
        planned.volume_gib,
    );
    // The limits `plan` makes when no archive argument is given (see `plan`).
    let maximum_inflated = (planned.spool_bytes / (2 << 30)) as u16;
    let inflated_gib = maximum_inflated.min(32);
    let default_limits = Limits {
        max_total_bytes: u64::from(inflated_gib) << 30,
        max_member_bytes: u64::from(inflated_gib.min(8)) << 30,
        ..Limits::default()
    };
    let keys = job.keys.clone().map(|mut keys| {
        keys.sort();
        keys.dedup();
        keys
    });
    let gib = |bytes: u64, default: u64| -> (Option<u32>, bool) {
        if bytes == default {
            (None, true)
        } else {
            // Not a whole number of GiB, or past u32: outside what a plan makes.
            let given = u32::try_from(bytes >> 30).ok();
            (given, given.is_some() && bytes.is_multiple_of(1 << 30))
        }
    };
    let (archive_inflated_gib, inflated_whole) =
        gib(job.limits.max_total_bytes, default_limits.max_total_bytes);
    let (archive_member_gib, member_whole) =
        gib(job.limits.max_member_bytes, default_limits.max_member_bytes);
    let other_limits = Limits {
        max_total_bytes: default_limits.max_total_bytes,
        max_member_bytes: default_limits.max_member_bytes,
        ..job.limits.clone()
    };
    let extras = keys.is_none()
        || job.only_over.is_some()
        || job.only_keys.is_some()
        || job.shard.is_some()
        || job.revalidate
        || job.transform_links.is_some()
        || job.fingerprints
        || other_limits != default_limits
        || !inflated_whole
        || !member_whole
        || planned.size.is_some()
        || !planned.scratch.is_volume()
        || planned.connection.is_none()
        || planned.destination.is_none();
    let reopen_kept_archives = match job.reopen_kept_archives {
        ReopenKeptArchives::Off => None,
        ReopenKeptArchives::Incomplete => Some("true".to_owned()),
        ReopenKeptArchives::All => Some("all".to_owned()),
    };
    Ok(IngestFacts {
        adapter: planned.adapter.clone(),
        instance: job.instance.clone(),
        connection: planned
            .connection
            .as_ref()
            .map(|pin| pin.name.clone())
            .unwrap_or_default(),
        keys,
        dry_run: job.dry_run,
        keep_archives: job.keep_archives,
        reopen_kept_archives,
        max_live_bytes: planned.max_live_bytes,
        usd_bound,
        max_minutes: Some(planned.max_minutes),
        continuation: job.resume.is_some(),
        extras,
        archive_inflated_gib,
        archive_member_gib,
        skip_over: job.skip_over,
        scratch_gib: planned
            .scratch
            .is_volume()
            .then_some(u32::from(planned.volume_gib)),
    })
}

fn volume_bytes(gib: u16) -> u64 {
    // Reserve 20% of the provisioned GiB for filesystem overhead.
    u64::from(gib) * (1 << 30) * 4 / 5
}

fn estimated_cost(usd_hourly: f64, droplet_ms: u64, volume_ms: u64, volume_gib: u16) -> f64 {
    usd_hourly * droplet_ms as f64 / 3_600_000.0
        + VOLUME_RATE_USD_GIB_MONTH * f64::from(volume_gib) * volume_ms as f64
            / (730.0 * 3_600_000.0)
}

pub(super) async fn plan(
    cx: &Context<'_>,
    host: &str,
    record: &Instance,
    args: &Value,
) -> Result<Value> {
    let name = args["connection"].as_str();
    let binding = if let Some(name) = name {
        let connections::Binding::DigitalOcean(binding) = connections::binding(record, name)?
        else {
            return Err(bad("the approved connection is not DigitalOcean Spaces"));
        };
        Some(binding)
    } else {
        spaces::binding(record)
    };
    let Some(binding) = binding else {
        return Ok(unready(
            vec!["Configure the approved DigitalOcean Spaces connection first.".into()],
            Value::Null,
            Value::Null,
        ));
    };
    if !super::data_enabled(record) {
        return Err(bad("Data and Data ingest must both be enabled."));
    }
    if args
        .get("source")
        .is_some_and(|source| source.as_str() != Some(ADAPTER))
        || args.get("bucket").is_some()
    {
        return Err(bad("The approved Spaces bucket is fixed."));
    }
    let prefix = super::spaces_prefix(&binding.prefix, args).map_err(bad)?;
    let link = match super::linked_id(record) {
        Some(account) => crate::linked::account_for_bound(cx.env, host, &record.id, &account)
            .await
            .ok(),
        None => None,
    };
    let store = data_store::store_name(record);
    let continued = match args.get("continue").filter(|v| !v.is_null()) {
        Some(prior) => {
            let prior = prior
                .as_str()
                .filter(|run| valid_run_id(run))
                .ok_or_else(|| bad("continue must be a Spaces run id"))?;
            let link = link
                .as_ref()
                .ok_or_else(|| bad("Link the instance to its approved Cloudflare account."))?;
            Some(throughput::continuation(link, &store, &record.id, prior).await?)
        }
        None => None,
    };
    let prefix = match &continued {
        Some((job, _)) => {
            let SourceSpec::S3 { prefix: kept, .. } = &job.source else {
                return Err(bad("the continued run has no Spaces source"));
            };
            if args.get("prefix").is_some() && kept != prefix {
                return Err(bad("a continuation keeps the continued run's prefix"));
            }
            kept.as_str()
        }
        None => prefix,
    };
    if !spaces::allows_prefix(&binding.prefix, prefix) {
        return Err(bad(
            "the continued prefix is outside the approved Spaces binding",
        ));
    }
    let keys = key_scope(args, prefix, continued.as_ref().map(|(job, _)| job))?;
    // Transform links (docs/plans/transform-links.md): named here, or kept from the continued run.
    let transform_links = match args.get("transform_links").filter(|v| !v.is_null()) {
        Some(arg) => super::transform_links_arg(cx.env, &record.id, arg).await?,
        None => continued
            .as_ref()
            .and_then(|(prior, _)| prior.transform_links.clone()),
    };
    let sizing = sizing(args)?;
    let volume_gib = sizing.scratch_gib;
    let max_minutes_arg = match args.get("max_minutes") {
        None | Some(Value::Null) => None,
        Some(_) => Some(range(args, "max_minutes", 0, 10, 24 * 60)?),
    };
    let measured = match &link {
        Some(link) => throughput::measured(cx.env, link, &store, &record.id, "digitalocean").await,
        None => None,
    };
    // Reserve one half of the scratch budget for the source archive and processing overhead.
    let maximum_inflated = (sizing.spool_bytes / (2 << 30)) as u16;
    let inflated_gib = range(
        args,
        "archive_inflated_gib",
        maximum_inflated.min(32),
        1,
        maximum_inflated,
    )?;
    let member_gib = range(
        args,
        "archive_member_gib",
        inflated_gib.min(8),
        1,
        inflated_gib,
    )?;
    let (keep_archives, archive_depth) =
        archive_options(args, continued.as_ref().map(|(prior, _)| prior))?;
    let reopen_kept_archives = reopen_option(
        args,
        continued.as_ref().map(|(prior, _)| prior),
        keep_archives,
    )?;
    let limits = Limits {
        max_depth: u32::from(archive_depth),
        max_total_bytes: u64::from(inflated_gib) << 30,
        max_member_bytes: u64::from(member_gib) << 30,
        ..Limits::default()
    };
    let run_id = hex(&Sha256::digest(webauthn::random()?.as_bytes()))[..32].to_owned();
    let dry_run = match (&continued, args["dry_run"].as_bool()) {
        (Some((job, _)), given) if given.is_some_and(|given| given != job.dry_run) => {
            return Err(bad(
                "a continuation keeps the continued run's dry-run setting",
            ));
        }
        (Some((job, _)), _) => job.dry_run,
        (None, given) => given.unwrap_or(true),
    };
    let max_live_bytes = if dry_run {
        None
    } else {
        Some(throughput::live_cap(args)?)
    };
    let mut max_minutes = max_minutes_arg.unwrap_or(30);
    let (sample, connection, source_origin) = if let Some(name) = name {
        if let Some(pin) = connections::owned_reference(record, name)? {
            if !pigeon_ingest::source_credentials::valid_read_path(prefix) {
                return Err(bad(
                    "This prefix cannot be read with the owning-account source transport.",
                ));
            }
            let (sample, origin) = match keys.as_deref() {
                Some(keys) => (
                    connections::owned_key_sample(cx.env, record, &pin, keys).await,
                    connections::source_origin_url(cx.env, record).await?,
                ),
                None => (
                    connections::owned_sample(cx.env, record, &pin, prefix).await,
                    connections::owned_origin(cx.env, record, &pin).await?,
                ),
            };
            (sample, Some(pin), Some(origin))
        } else {
            return Ok(unready(
                vec!["Stage the owning-account Spaces key and apply its Data Worker plan before starting a named run.".into()],
                Value::Null,
                Value::Null,
            ));
        }
    } else {
        (
            match keys.as_deref() {
                Some(keys) => spaces::ingest_key_sample(record, cx.env, keys).await,
                None => spaces::ingest_sample(record, cx.env, prefix).await,
            },
            None,
            None,
        )
    };
    let mut missing = Vec::new();
    let mut sampled_listing = None;
    let (mut est, sample) = match sample {
        Ok(listing) => {
            let (bytes, objects, extrapolated, sample) =
                sample_size(&listing, args, keys.as_ref().map(Vec::len))?;
            sampled_listing = Some(listing);
            if keys.is_none() && sample["objects"] == 0 {
                missing.push("The chosen Spaces prefix contains no objects.".into());
            }
            let planned = throughput::plan_estimate(
                Host::DigitalOcean,
                bytes,
                objects,
                extrapolated,
                measured,
            );
            max_minutes = u16::try_from(throughput::deadline(
                Host::DigitalOcean,
                &planned,
                max_minutes_arg.map(u64::from),
            )?)
            .map_err(|_| bad("max_minutes is out of range"))?;
            // Priced below, once the Droplet size is confirmed.
            let mut est = serde_json::to_value(&planned)?;
            if let Some(assumptions) = est["assumptions"].as_array_mut() {
                assumptions.push(json!("Archive expansion can add egress and R2 writes. Cleanup and build time can extend the observed resource lifetime."));
                if transform_links.as_ref().is_some_and(|t| {
                    t.policy == pigeon_ingest::transform_links::Policy::SkipTransformed
                }) {
                    assumptions.push(json!(pigeon_ingest::transform_links::SKIP_NOTE));
                }
            }
            (est, sample)
        }
        Err(_) if keys.is_some() => {
            missing.push("Pigeon could not HEAD the requested Spaces keys. For a named connection, apply the Data Worker with exact-key support first.".into());
            (Value::Null, Value::Null)
        }
        Err(_) => {
            missing.push(
                "Pigeon could not list the approved prefix with the saved read-only Spaces key."
                    .into(),
            );
            (Value::Null, Value::Null)
        }
    };
    let Some(account) = super::linked_id(record) else {
        missing.push("Link the instance to its approved Cloudflare account.".into());
        return Ok(unready(missing, est, sample));
    };
    let Some(audit_bucket) = jobs_audit::configured_bucket(record) else {
        missing.push("Configure the private Jobs audit bucket before provisioning compute.".into());
        return Ok(unready(missing, est, sample));
    };
    if data_store::reach(cx.env, record).await.is_err() {
        missing.push("Provision the Data collection with the approved instance plan first.".into());
    }
    let bucket = data_bucket(record);
    let dest = match crate::linked::account_for_bound(cx.env, host, &record.id, &account).await {
        Ok(link) if r2::require_private_bucket(&link, &bucket).await.is_ok() => Some(link),
        _ => {
            missing.push("Pigeon could not verify the instance's private R2 data bucket.".into());
            None
        }
    };
    if let Some(link) = &dest
        && r2::require_private_bucket(link, &named_bucket(audit_bucket))
            .await
            .is_err()
    {
        missing.push("Pigeon could not verify the private Jobs audit bucket.".into());
    }
    if bucket.name == audit_bucket {
        missing.push("The data and Jobs audit buckets must be distinct.".into());
    }
    // Legacy destinations do not issue a managed grant. Still check an exact-key
    // live run against the requested cap, using the measured byte count.
    if connection.is_none()
        && keys.is_some()
        && let Some(listing) = &sampled_listing
        && let Err(why) = throughput::live(args, dry_run, listing, true)?
    {
        missing.push(why);
    }
    let mut live = None;
    let destination = if connection.is_some() {
        match managed_destination::ready(cx.env, record).await {
            Ok(target) => {
                if let Some(listing) = &sampled_listing {
                    match throughput::live(args, dry_run, listing, target.multipart)? {
                        Ok(allowed) => live = Some(allowed),
                        Err(why) => missing.push(why),
                    }
                }
                let bytes = est["bytes"].as_u64().unwrap_or_default();
                let objects = est["objects"].as_u64().unwrap_or_default();
                Some(target.review(bytes, objects, dry_run))
            }
            Err(error) => {
                missing.push(error.to_string());
                None
            }
        }
    } else {
        if check_destination(cx.env, record, &account).await.is_err() {
            missing.push("Configure the bucket-scoped R2 credential for the Data runner.".into());
        }
        None
    };
    // A size other than the default is checked against DigitalOcean's own size list.
    let size_check = sizing.size.slug != provider::SIZE;
    let size_slug = sizing.size.slug.to_owned();
    let mut listed = None;
    let compute = if connection.is_some() {
        match super::digitalocean_compute::ready(cx.env, record, &binding.region).await {
            Ok(broker) => {
                if size_check {
                    listed = Some(
                        broker
                            .command::<Option<provider::Offered>>(
                                cx.env,
                                &record.id,
                                Command::Size {
                                    region: binding.region.clone(),
                                    slug: size_slug.clone(),
                                },
                            )
                            .await
                            .map_err(|_| {
                                "The Data Worker could not read DigitalOcean's size list. Apply the instance plan to update the Data Worker before choosing a size.".to_string()
                            }),
                    );
                }
                Some(broker)
            }
            Err(error) => {
                missing.push(error.to_string());
                None
            }
        }
    } else {
        match health::for_ingest(cx.env, record).await {
            Ok(credential) => {
                let pat = health::open(cx.env, &record.id, &credential).await?;
                let target = provider::Target::new(&run_id, &binding.region)?;
                if provider::find_volume(&FetchTransport, &pat, &target)
                    .await
                    .is_err()
                {
                    missing.push(
                        "The saved compute key cannot read DigitalOcean Block Storage.".into(),
                    );
                }
                if size_check {
                    listed = Some(
                        provider::offered(&FetchTransport, &pat, &size_slug, &binding.region)
                            .await
                            .map_err(|_| {
                                "Pigeon could not read DigitalOcean's size list with the saved compute key.".to_string()
                            }),
                    );
                }
            }
            Err(_) => missing
                .push("Configure the instance's DigitalOcean compute credential first.".into()),
        }
        None
    };
    let chosen = match listed {
        Some(Ok(offered)) => match listed_size(sizing.size, offered.as_ref()) {
            Ok(chosen) => Some(chosen),
            Err(why) => {
                missing.push(why);
                None
            }
        },
        Some(Err(why)) => {
            missing.push(why);
            None
        }
        None => None,
    };
    let usd_hourly = chosen
        .as_ref()
        .map_or(DROPLET_RATE_USD_HOUR, |chosen| chosen.usd_hourly);
    if est.is_object() {
        let since = u64::from(max_minutes) * MINUTE_MS;
        let volume_since = if sizing.scratch.is_volume() { since } else { 0 };
        est["compute_and_volume_at_deadline_usd"] =
            json!(estimated_cost(usd_hourly, since, volume_since, volume_gib));
        est["droplet_usd_hourly"] = json!(usd_hourly);
    }
    let commit = match super::Ingest::commit(args) {
        Ok(commit)
            if (source_origin.is_some() || keys.is_some())
                && option_env!("PIGEON_COMMIT") != Some(&commit) =>
        {
            missing.push(
                "Use this deployed revision for an owning-account or exact-key Spaces runner."
                    .into(),
            );
            None
        }
        Ok(commit) => Some(commit),
        Err(error) => {
            missing.push(error);
            None
        }
    };
    let (Some(commit), Some(team)) = (commit, team(record)) else {
        return Ok(unready(missing, est, sample));
    };
    if !missing.is_empty() {
        return Ok(unready(missing, est, sample));
    }

    let job = JobSpec {
        run: run_id,
        instance: record.id.clone(),
        source: SourceSpec::S3 {
            account: name.map_or_else(
                || "digitalocean:instance".into(),
                |name| format!("digitalocean:{name}"),
            ),
            endpoint: format!("https://{}.digitaloceanspaces.com", binding.region),
            region: binding.region.clone(),
            bucket: binding.bucket.clone(),
            prefix: prefix.into(),
        },
        dest: DestSpec {
            endpoint: hosts::r2_endpoint(&account),
            bucket: bucket.name,
        },
        dry_run,
        keep_archives,
        fingerprints: args["fingerprints"].as_bool().unwrap_or(false),
        limits,
        threads: throughput::THREADS,
        commit,
        max_minutes: Some(u64::from(max_minutes)),
        resume: continued.as_ref().map(|(_, resume)| resume.clone()),
        skip_over: live.as_ref().and_then(|allowed| allowed.skip_over),
        shard: None,
        // A continuation of a run that took only large objects takes only those too.
        only_over: continued.as_ref().and_then(|(prior, _)| prior.only_over),
        only_keys: continued
            .as_ref()
            .and_then(|(prior, _)| prior.only_keys.clone()),
        keys,
        revalidate: continued
            .as_ref()
            .is_some_and(|(prior, _)| prior.revalidate),
        transform_links,
        reopen_kept_archives,
    };
    if continued
        .as_ref()
        .is_some_and(|(prior, _)| prior.source != job.source)
    {
        return Err(bad(
            "the continued run's source changed; plan a new run instead",
        ));
    }
    let approval = Planned {
        adapter: ADAPTER.into(),
        job,
        account,
        team: team.into(),
        revision: record.version,
        audit_bucket: audit_bucket.into(),
        volume_gib,
        spool_bytes: sizing.spool_bytes,
        max_minutes,
        bootstrap: bootstrap_policy(sizing.size.slug, sizing.scratch),
        connection,
        source_origin,
        destination,
        compute,
        size: chosen,
        scratch: sizing.scratch,
        max_live_bytes,
    };
    let size_line = match &approval.size {
        Some(chosen) => format!(
            "{} ({} vCPU, {} GiB RAM, {} GB local disk, ${}/hour as DigitalOcean's size list prices it)",
            chosen.slug,
            chosen.vcpus,
            chosen.memory_mib / 1024,
            chosen.disk_gb,
            chosen.usd_hourly
        ),
        None => format!(
            "{} ({} vCPU, {} GiB RAM, {} GB local disk, about ${DROPLET_RATE_USD_HOUR}/hour)",
            sizing.size.slug,
            sizing.size.vcpus,
            sizing.size.memory_mib / 1024,
            sizing.size.disk_gb
        ),
    };
    let scratch_line = match sizing.scratch {
        Scratch::Volume => format!("{volume_gib} GiB attached scratch volume"),
        Scratch::Local => format!(
            "{volume_gib} GiB scratch on the Droplet's own disk (no volume; at most {} GiB fits beside the system and the runner's build)",
            local_scratch_gib(sizing.size)
        ),
    };
    let cleanup_line = match sizing.scratch {
        Scratch::Volume => {
            "Delete the owned Droplet and then the detached scratch volume. Confirm absence and export terminal audit."
        }
        Scratch::Local => {
            "Delete the owned Droplet, its local scratch with it. Confirm absence and export terminal audit."
        }
    };
    let source_line = match &approval.job.keys {
        Some(keys) => format!(
            "Read only {} exact Spaces keys ({} bytes present, {} missing at plan time); no prefix listing.",
            keys.len(),
            sample["bytes"],
            sample["missing_keys"]
        ),
        None => format!(
            "Read Spaces {} in {} under prefix {}.",
            binding.bucket, binding.region, prefix
        ),
    };
    let mut summary = json!({
        "instance": record.id,
        "size": approval.size_slug(),
        "scratch": sizing.scratch,
        "plan":[
            source_line,
            format!("Run one {size_line} Droplet on {} with {scratch_line} for at most {} minutes before cleanup.",provider::IMAGE,max_minutes),
            format!("Build commit {} and write run records to {}.",approval.job.commit,approval.job.dest.bucket),
            format!("Limit ZIP inflation to {inflated_gib} GiB or {} times the ZIP's own size per archive tree, whichever is more, and {member_gib} GiB per member, opening ZIPs nested up to {archive_depth} levels deep.", pigeon_ingest::archive::EXPANSION_FACTOR),
            archives_line(keep_archives),
            if dry_run {"Dry run. Read and report without writing payloads."} else if keep_archives {"Copy exact unique payloads, archive containers, and extracted members."} else {"Copy exact unique payloads and extracted members."},
            cleanup_line,
            "End the run if the runner reports it failed and writes no report within a few minutes, with the runner's counters and error."
        ],
        "estimate":est,
    });
    if let Some(broker) = &approval.compute {
        summary["compute"] = json!({
            "owner": "linked_instance",
            "team": broker.pin.team,
            "generation": broker.pin.generation,
        });
    }
    if let Some(plan) = summary["plan"].as_array_mut() {
        if let Ok(planned) = serde_json::from_value::<estimate::Estimate>(est.clone()) {
            plan.push(json!(throughput::time_line(&planned)));
        }
        if let Some((_, resume)) = &continued {
            let line = if approval.job.keys.is_some() {
                format!(
                    "Continue run {} from its checkpoint with the same exact key list.",
                    resume.run
                )
            } else {
                throughput::continue_line(resume)
            };
            plan.insert(0, json!(line));
        }
        if let Some(allowed) = &live {
            plan.extend(allowed.notes.iter().map(|note| json!(note)));
        }
        if let Some(option) = &approval.job.transform_links {
            plan.push(json!(pigeon_ingest::transform_links::plan_line(option)));
        }
        if let Some(line) = reopen_line(approval.job.reopen_kept_archives) {
            plan.push(json!(line));
        }
        if let Some(cap) = approval.max_live_bytes {
            plan.push(json!(format!("Live cap: {cap} bytes")));
        }
    }
    if let Some(reviewed) = &approval.destination {
        let grant = format!(
            "Use a Data Worker run grant limited to {} write bytes, {} write attempts and 16 MiB per atomic payload.",
            reviewed.max_bytes, reviewed.max_objects
        );
        if let Some(plan) = summary["plan"].as_array_mut() {
            plan.push(json!(grant));
        }
    }
    let caller = cx
        .caller
        .ok_or_else(|| bad("Planning requires a known caller."))?;
    let person = caller
        .acting_for
        .as_ref()
        .ok_or_else(|| bad("Planning requires a linked person."))?;
    let payload = serde_json::to_value(&approval)?;
    let kind = Kind::Other(KIND.into());
    let digest = payload_digest(&kind, &approval.job.run, &payload);
    let made = directory(cx.env, "approval.create", json!({
        "kind":KIND,"subject":approval.job.run,"digest":digest,"summary":summary,
        "payload":payload,"caller_id":caller.user.id,"approver_id":person.id,"pending_ms":super::PENDING_MS,
    })).await?;
    Ok(json!({
        "applies":true,"job":review_job(&approval.job)?,"estimate":est,"sample":sample,"plan":summary["plan"],
        "size":approval.size_slug(),"scratch":approval.scratch,"spool_bytes":approval.spool_bytes,
        "approval":made["record"]["id"],"waits_until_ms":made["record"]["expires_ms"],
        "note":"Passkey approval starts the scheduled run once. Follow it with approvals_status and data_ingest_status.",
    }))
}

/// Object names belong in the private job, not the plan response or the Jobs view.
fn review_job(job: &JobSpec) -> Result<Value> {
    let mut view = serde_json::to_value(job)?;
    if let (Some(keys), Some(fields)) = (&job.keys, view.as_object_mut()) {
        fields.remove("keys");
        fields.insert("key_count".into(), json!(keys.len()));
        if let Some(checkpoint) = fields
            .get_mut("resume")
            .and_then(|r| r["checkpoint"].as_object_mut())
        {
            checkpoint.remove("after_key");
            checkpoint.remove("inside");
        }
    }
    Ok(view)
}

/// The deepest ZIP nesting a plan may open (`archive_depth`).
pub const MAX_ARCHIVE_DEPTH: u16 = 20;

/// A plan's archive options from its arguments (docs/plans/ingest.md 13.2): `keep_archives`
/// (default true) and `archive_depth`, how deep nested ZIPs are opened (1 to
/// [`MAX_ARCHIVE_DEPTH`], default 3). A continuation of `prior` keeps its settings unless given.
pub fn archive_options(args: &Value, prior: Option<&JobSpec>) -> Result<(bool, u16)> {
    let keep_archives = match args.get("keep_archives") {
        None | Some(Value::Null) => prior.is_none_or(|p| p.keep_archives),
        Some(keep) => keep
            .as_bool()
            .ok_or_else(|| bad("keep_archives must be true or false"))?,
    };
    let default_depth = prior
        .map_or(Limits::default().max_depth, |p| p.limits.max_depth)
        .clamp(1, u32::from(MAX_ARCHIVE_DEPTH));
    let archive_depth = range(
        args,
        "archive_depth",
        u16::try_from(default_depth).unwrap_or(MAX_ARCHIVE_DEPTH),
        1,
        MAX_ARCHIVE_DEPTH,
    )?;
    Ok((keep_archives, archive_depth))
}

/// Read the reopen mode, inheriting it on continuation unless overridden, and check it against
/// the effective `keep_archives` setting.
pub fn reopen_option(
    args: &Value,
    prior: Option<&JobSpec>,
    keep_archives: bool,
) -> Result<ReopenKeptArchives> {
    let mode = match args.get("reopen_kept_archives") {
        None | Some(Value::Null) => {
            prior.map_or(ReopenKeptArchives::Off, |p| p.reopen_kept_archives)
        }
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_| bad("reopen_kept_archives must be true, false, or \"all\""))?,
    };
    mode.validate(keep_archives).map_err(bad)?;
    Ok(mode)
}

/// Explain which ZIPs will be reopened in the approval plan.
pub fn reopen_line(mode: ReopenKeptArchives) -> Option<&'static str> {
    match mode {
        ReopenKeptArchives::Off => None,
        ReopenKeptArchives::Incomplete => Some(REOPEN_LINE),
        ReopenKeptArchives::All => Some(
            "Read and open again every listed ZIP with a matching stored sighting, including ZIPs opened completely before, rather than skipping them as unchanged. Record ZIPs opened completely as not kept, with extraction proof; leave their existing blobs in R2.",
        ),
    }
}

/// The plan line of a run with `reopen_kept_archives: true`.
pub const REOPEN_LINE: &str = "Read and open again each ZIP an earlier run stored whole without opening it completely (not opened, too large for scratch, a suspected bomb or too many entries), rather than skipping it as unchanged; with keep_archives false one now opened completely is recorded not kept, its blob left in R2. Needs a Data Worker that reports those flags (apply the instance plan first); an older one reopens nothing.";

/// The plan line for `keep_archives` (docs/plans/ingest.md 13.2).
pub fn archives_line(keep_archives: bool) -> &'static str {
    if keep_archives {
        "Keep each ZIP container whole as well as its extracted members."
    } else {
        "Store extracted members only: a ZIP opened completely, every member stored or already held, is not kept; any other ZIP (too deep, too large, a bomb, an unreadable or failed member) is kept whole."
    }
}

fn named_bucket(name: &str) -> r2::Bucket {
    r2::Bucket {
        name: name.to_owned(),
        jurisdiction: None,
    }
}

fn data_bucket(record: &Instance) -> r2::Bucket {
    named_bucket(&data_store::store_name(record))
}

async fn destination_keys(env: &Env, record: &Instance) -> Result<s3::Keys> {
    let key = secret_value(env, &hosts::r2_slot(&record.id))
        .await
        .ok_or_else(|| bad("The Data bucket runner credential is missing."))?;
    s3::parse_keys(&key)
}

async fn check_destination(env: &Env, record: &Instance, account: &str) -> Result<()> {
    let keys = destination_keys(env, record).await?;
    let endpoint = s3::Endpoint {
        base: hosts::r2_endpoint(account),
        region: "auto".into(),
    };
    s3::send(
        Method::Head,
        &endpoint,
        &s3::object_path(&data_store::store_name(record), ""),
        &[],
        &[],
        &keys,
    )
    .await?;
    Ok(())
}

fn keys_string(keys: s3::Keys) -> String {
    format!("{}:{}", keys.access_key_id, keys.secret_access_key)
}

pub(super) fn is_plan(raw: &Value) -> bool {
    raw["adapter"].as_str() == Some(ADAPTER)
}

async fn current_binding(env: &Env, p: &Planned) -> Result<Option<Instance>> {
    Ok(instances::one(env, &p.job.instance)
        .await?
        .filter(|record| bound(record, p)))
}

async fn current(env: &Env, p: &Planned) -> Result<Instance> {
    current_binding(env, p)
        .await?
        .ok_or_else(|| bad("The approved Spaces or Data scope changed. Plan the run again."))
}

pub(super) async fn start(
    cx: &Context<'_>,
    host: &str,
    id: &str,
    approval: &Value,
    args: &Value,
) -> Result<Value> {
    let p: Planned = serde_json::from_value(approval["payload"].clone())?;
    p.job
        .reopen_kept_archives
        .validate(p.job.keep_archives)
        .map_err(bad)?;
    let caller = cx
        .caller
        .ok_or_else(|| bad("Starting requires a known caller."))?;
    if !valid_run_id(&p.job.run)
        || approval["subject"].as_str() != Some(&p.job.run)
        || p.bootstrap != plan_policy(&p)
        || args
            .get("instance")
            .is_some_and(|instance| instance.as_str() != Some(&p.job.instance))
    {
        return Err(bad("The ingest start does not match the approved scope."));
    }
    crate::membership::check_tool(
        cx,
        super::NAME,
        "data_ingest_start",
        &json!({"instance":p.job.instance}),
    )
    .await?;
    let env = cx.env;
    let record = current(env, &p).await?;
    if record.version != p.revision {
        return Err(bad(
            "The approved instance settings changed. Plan the run again.",
        ));
    }
    let link = crate::linked::account_for_bound(env, host, &record.id, &p.account).await?;
    let credential = match (&p.connection, &p.compute) {
        (Some(_), Some(reviewed)) if p.source_origin.is_some() => {
            let binding = source_binding(&record, p.connection.as_ref())?;
            if &super::digitalocean_compute::ready(env, &record, &binding.region).await? != reviewed
            {
                return Err(bad(
                    "The approved DigitalOcean compute generation changed. Plan again.",
                ));
            }
            None
        }
        (None, None) => Some(health::for_ingest(env, &record).await?),
        _ => {
            return Err(bad(
                "Plan the Spaces run again with an instance-owned compute credential.",
            ));
        }
    };
    match (&p.connection, p.source_origin.as_deref()) {
        (Some(pin), Some(origin)) if p.job.keys.is_some() => {
            if connections::owned_key_origin(env, &record, pin).await? != origin {
                return Err(bad("The approved owning Data Worker changed. Plan again."));
            }
        }
        (Some(pin), Some(origin))
            if connections::owned_origin(env, &record, pin).await? == origin => {}
        (_, None) => {
            source_keys(env, &record, p.connection.as_ref()).await?;
        }
        _ => return Err(bad("The approved owning Data Worker changed. Plan again.")),
    }
    match (&p.connection, &p.destination) {
        (Some(_), Some(reviewed)) => {
            if managed_destination::ready(env, &record).await?.origin != reviewed.origin {
                return Err(bad("The approved Data Worker changed. Plan again."));
            }
        }
        (None, None) => check_destination(env, &record, &p.account).await?,
        _ => return Err(bad("The approved managed destination is incomplete.")),
    }
    let bucket = data_bucket(&record);
    r2::require_private_bucket(&link, &bucket).await?;
    r2::require_private_bucket(&link, &named_bucket(&p.audit_bucket)).await?;
    let kind = Kind::Other(KIND.into());
    let digest = payload_digest(&kind, &p.job.run, &approval["payload"]);
    let taken = directory(
        env,
        "approval.take",
        json!({
            "id":id,"digest":digest,"caller_id":caller.user.id,
        }),
    )
    .await?;
    if let Some(why) = taken["refused"].as_str() {
        return Err(bad(format!("The ingest plan did not start. {why}")));
    }
    if current(env, &p).await?.version != p.revision {
        return Err(bad(
            "The approved instance settings changed. Plan the run again.",
        ));
    }
    r2::put(
        &link,
        &bucket,
        &manifest::job_key(&p.job.run),
        "application/json",
        serde_json::to_vec(&p.job)?,
    )
    .await?;
    let time = now();
    let record = Run {
        approval: id.into(),
        credential,
        started_ms: time,
        next_ms: time,
        deadline_ms: time + u64::from(p.max_minutes) * MINUTE_MS,
        lease_until_ms: 0,
        stage: Stage::QueueDroplet,
        volume: None,
        droplet: None,
        volume_attempt_ms: None,
        droplet_attempt_ms: None,
        volume_deleted_ms: None,
        droplet_deleted_ms: None,
        boot_hash: None,
        outcome: None,
        counts: None,
        terminal: None,
        audit: ExportStatus::Pending,
        retrying: false,
        refused: None,
        attach_refusals: 0,
        retry_error: None,
        runner_ending_ms: None,
        runner_error: None,
        plan: p,
    };
    super::keep(
        env,
        &key(&record.plan.job.run),
        &serde_json::to_string(&record)?,
    )
    .await?;
    Ok(
        json!({"instance":record.plan.job.instance,"run":record.plan.job.run,
        "stage":record.stage,"deadline_ms":record.deadline_ms}),
    )
}

async fn load(env: &Env, id: &str) -> Result<Option<(String, Run)>> {
    if !valid_run_id(id) {
        return Ok(None);
    }
    setting(env, &key(id))
        .await?
        .map(|raw| {
            let job = serde_json::from_str(&raw)?;
            Ok((raw, job))
        })
        .transpose()
}

async fn replace(env: &Env, before: &str, job: &Run) -> Result<Option<String>> {
    let raw = serde_json::to_string(job)?;
    let written = directory(
        env,
        "setting.replace",
        json!({
            "key":key(&job.plan.job.run),"previous":before,"value":raw,"ttl_ms":KEPT_MS,
        }),
    )
    .await?
        == true;
    Ok(written.then_some(raw))
}

fn checked_job_for(job: &Run, instance: &str) -> Result<()> {
    if job.plan.job.instance != instance {
        return Err(bad("The ingest run belongs to a different instance."));
    }
    Ok(())
}

fn run_record(job: &Run) -> RunRecord {
    let p = &job.plan.job;
    let (bucket, region) = match &p.source {
        SourceSpec::S3 { bucket, region, .. } => (bucket.clone(), region.clone()),
        _ => (String::new(), String::new()),
    };
    RunRecord {
        run: p.run.clone(),
        instance: p.instance.clone(),
        host: ADAPTER.into(),
        source: "digitalocean:instance".into(),
        bucket,
        region,
        vm: job.droplet.map(|id| id.to_string()),
        scaleway_volumes: Vec::new(),
        scaleway: None,
        vm_deleted: job.droplet_deleted_ms.is_some() || job.stage == Stage::Done,
        destination: Some(p.dest.clone()),
        data_worker: None,
        approval: job.approval.clone(),
        commit: p.commit.clone(),
        dry_run: p.dry_run,
        started_ms: job.started_ms as i64,
    }
}

pub(super) async fn runs(env: &Env, instance: &str) -> Result<Vec<RunRecord>> {
    let rows: Vec<String> = serde_json::from_value(
        directory(
            env,
            "data-ingest.droplet.list",
            json!({"instance":instance}),
        )
        .await?,
    )?;
    rows.into_iter()
        .map(|raw| {
            let job: Run = serde_json::from_str(&raw)?;
            checked_job_for(&job, instance)?;
            Ok(run_record(&job))
        })
        .collect()
}

/// What Jobs reads of the instance's DigitalOcean runs (docs/plans/jobs-unified.md): read-only.
pub(crate) async fn facts(
    env: &Env,
    instance: &str,
) -> Result<Vec<(RunRecord, crate::jobs::IngestFacts)>> {
    let rows: Vec<String> = serde_json::from_value(
        directory(
            env,
            "data-ingest.droplet.list",
            json!({"instance":instance}),
        )
        .await?,
    )?;
    let time = now();
    let word = |v: Value| v.as_str().map(str::to_string);
    rows.into_iter()
        .map(|raw| {
            let job: Run = serde_json::from_str(&raw)?;
            checked_job_for(&job, instance)?;
            let estimated = match &job.terminal {
                Some(t) => t.estimated_usd_micros.unwrap_or(0) as f64 / 1_000_000.0,
                None => estimated_cost(
                    job.plan.usd_hourly(),
                    elapsed(
                        job.droplet_attempt_ms,
                        Some(job.droplet_deleted_ms.unwrap_or(time)),
                    ),
                    elapsed(
                        job.volume_attempt_ms,
                        Some(job.volume_deleted_ms.unwrap_or(time)),
                    ),
                    job.plan.volume_gib,
                ),
            };
            let facts = crate::jobs::IngestFacts {
                job: Some(review_job(&job.plan.job)?),
                deadline_ms: Some(job.deadline_ms as i64),
                audit_status: Some(job.audit),
                stage: word(serde_json::to_value(job.stage)?),
                managed: true,
                estimated_usd: Some(estimated),
                terminal: job.outcome.map(|outcome| crate::jobs::Ended {
                    outcome: word(serde_json::to_value(outcome).unwrap_or_default())
                        .unwrap_or_else(|| "failed".into()),
                    finished_ms: job.terminal.as_ref().map(|t| t.finished_ms as i64),
                    counters: None,
                }),
                ..Default::default()
            };
            Ok((run_record(&job), facts))
        })
        .collect()
}

async fn read_document(env: &Env, host: &str, job: &Run, path: &str) -> Result<Option<Vec<u8>>> {
    let link =
        crate::linked::account_for_bound(env, host, &job.plan.job.instance, &job.plan.account)
            .await?;
    r2::get(&link, &named_bucket(&job.plan.job.dest.bucket), path).await
}

pub(super) async fn read(
    env: &Env,
    host: &str,
    instance: &str,
    id: &str,
    report: bool,
) -> Result<Option<Value>> {
    let Some((_, job)) = load(env, id).await? else {
        return Ok(None);
    };
    checked_job_for(&job, instance)?;
    let path = if report {
        manifest::report_key(id)
    } else {
        manifest::status_key(id)
    };
    let result = read_document(env, host, &job, &path).await;
    let details = if report {
        result?
    } else {
        result.ok().flatten()
    }
    .map(|bytes| serde_json::from_slice::<Value>(&bytes))
    .transpose()?;
    if report {
        let mut data = details.unwrap_or_else(|| json!({"run":id,"report":null}));
        super::cap_report(&mut data);
        return Ok(Some(data));
    }
    Ok(Some(json!({
        "run":run_record(&job),"stage":job.stage,"status":details,"deadline_ms":job.deadline_ms,
        "volume":job.volume,"droplet_deleted_ms":job.droplet_deleted_ms,"volume_deleted_ms":job.volume_deleted_ms,
        "terminal":job.terminal,"audit_status":job.audit,"retrying":job.retrying,
        "size":job.plan.size_slug(),"scratch":job.plan.scratch,
        "runner_ending_ms":job.runner_ending_ms,
        "last_error":job.refused.as_ref().or(job.runner_error.as_ref())
            .or(job.retry_error.as_ref().filter(|_| job.retrying)),
    })))
}

pub(super) async fn cancel(env: &Env, instance: &str, id: &str) -> Result<Option<Value>> {
    let Some((prior, mut job)) = load(env, id).await? else {
        return Ok(None);
    };
    checked_job_for(&job, instance)?;
    if job.lease_until_ms > now() {
        return Err(bad(
            "The maintenance tick is updating this run. Try again shortly.",
        ));
    }
    if job.outcome.is_none() {
        cleanup(&mut job, PipelineOutcome::Cancelled);
        job.next_ms = now();
        if replace(env, &prior, &job).await?.is_none() {
            return Err(bad(
                "The ingest run changed while cancelling. Try again shortly.",
            ));
        }
    }
    Ok(Some(
        json!({"run":id,"stage":job.stage,"outcome":job.outcome}),
    ))
}

fn bootstrap_script(
    job: &Run,
    target: &provider::Target<'_>,
    host: &str,
    boot: &str,
) -> Result<String> {
    render_bootstrap(&Boot {
        run: &job.plan.job.run,
        volume_name: target.name(),
        commit: &job.plan.job.commit,
        token: boot,
        host,
        deadline_s: job.deadline_ms / 1_000,
        spool_bytes: job.plan.spool_bytes,
        scratch: job.plan.scratch,
    })
}

/// What a Droplet's bootstrap is rendered with.
pub struct Boot<'a> {
    pub run: &'a str,
    pub volume_name: &'a str,
    pub commit: &'a str,
    pub token: &'a str,
    pub host: &'a str,
    pub deadline_s: u64,
    pub spool_bytes: u64,
    pub scratch: Scratch,
}

/// The Droplet's cloud-init script: validated assignments, then the fixed bootstrap.
pub fn render_bootstrap(boot: &Boot<'_>) -> Result<String> {
    let (run, host) = (boot.run, boot.host);
    if !hosts::is_commit(boot.commit)
        || !valid_run_id(run)
        || boot.volume_name != format!("pigeon-ingest-{run}")
        || !host.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-')
        })
        || !boot
            .token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(bad("Invalid ingest bootstrap binding."));
    }
    let body = BOOTSTRAP
        .strip_prefix("#!/bin/bash\n")
        .ok_or_else(|| bad("Invalid ingest bootstrap template."))?;
    Ok(format!(
        "#!/bin/bash\nRUN='{}'\nVOLUME_NAME='{}'\nCOMMIT='{}'\nBOOT_TOKEN='{}'\nBOOT_URL='https://{}{}'\nDEADLINE_SECONDS='{}'\nSPOOL_BYTES='{}'\nSCRATCH='{}'\n{}",
        run,
        boot.volume_name,
        boot.commit,
        boot.token,
        host,
        BOOT_PATH,
        boot.deadline_s,
        boot.spool_bytes,
        boot.scratch.word(),
        body,
    ))
}

pub async fn bootstrap(env: &Env, host: &str, mut request: Request) -> Result<Response> {
    let auth = request.headers().get("Authorization")?;
    let Some(token) = auth
        .as_deref()
        .and_then(|value| value.strip_prefix("Bearer "))
    else {
        return Response::error("Unauthorized", 401);
    };
    if !(32..=128).contains(&token.len())
        || request
            .headers()
            .get("Content-Length")?
            .and_then(|len| len.parse::<u32>().ok())
            .is_none_or(|len| len > 100)
    {
        return Response::error("Unauthorized", 401);
    }
    let body: Value = request.json().await?;
    let Some(id) = body["run"].as_str() else {
        return Response::error("Unauthorized", 401);
    };
    let Some((prior, mut job)) = load(env, id).await? else {
        return Response::error("Unauthorized", 401);
    };
    let digest = oauth::hash(token);
    if job.boot_hash.as_deref() != Some(&digest)
        || now() >= job.deadline_ms
        || !matches!(
            job.stage,
            Stage::FindDroplet
                | Stage::QueueVolume
                | Stage::FindVolume
                | Stage::AttachVolume
                | Stage::Running
        )
        || job.outcome.is_some()
    {
        return Response::error("Unauthorized", 401);
    }
    if job.stage != Stage::Running || job.lease_until_ms > now() {
        return Response::error("Retry provisioned runner", 409);
    }
    let record = current(env, &job.plan).await?;
    let binding = source_binding(&record, job.plan.connection.as_ref())?;
    let Some(id) = job.droplet else {
        return Response::error("Retry provisioned runner", 409);
    };
    let Some(peer) = request
        .headers()
        .get("CF-Connecting-IP")?
        .and_then(|value| value.parse::<std::net::Ipv4Addr>().ok())
    else {
        return Response::error("Unauthorized", 401);
    };
    let computer = Computer::for_run(env, &job).await?;
    let target = provider::Target::new(&job.plan.job.run, &binding.region)?;
    let address = computer
        .call(
            env,
            &job.plan.job.instance,
            Command::DropletIp {
                run: job.plan.job.run.clone(),
                region: binding.region.clone(),
                id,
            },
            async |pat| provider::public_ipv4(&FetchTransport, pat, &target, id).await,
        )
        .await?;
    match address {
        None => return Response::error("Retry provisioned runner", 409),
        Some(address) if address != peer => return Response::error("Unauthorized", 401),
        Some(_) => {}
    }
    let link = crate::linked::account_for_bound(env, host, &record.id, &job.plan.account).await?;
    r2::require_private_bucket(&link, &data_bucket(&record)).await?;
    let mut credentials = json!({"job": job.plan.job});
    match (&job.plan.connection, job.plan.source_origin.as_deref()) {
        (Some(pin), Some(origin)) => {
            let source = connections::owned_runner(
                env,
                &record,
                pin,
                origin,
                &job.plan.job,
                job.deadline_ms as i64,
            )
            .await?;
            credentials[pigeon_ingest::source_credentials::RUN_ENV] = json!(source);
        }
        (_, None) => {
            let source = source_keys(env, &record, job.plan.connection.as_ref()).await?;
            credentials["SOURCE_KEYS"] = json!(keys_string(source));
        }
        _ => return Err(bad("The approved owning-account source is incomplete.")),
    }
    match (&job.plan.connection, &job.plan.destination) {
        (Some(_), Some(reviewed)) => {
            let target = managed_destination::ready(env, &record).await?;
            let grant = target.issue(
                &job.plan.job,
                now() as i64,
                job.deadline_ms as i64,
                reviewed,
            )?;
            credentials["INGEST_DESTINATION"] = json!(grant);
        }
        (None, None) => {
            credentials["DEST_KEYS"] = json!(keys_string(destination_keys(env, &record).await?));
        }
        _ => return Err(bad("The approved managed destination is incomplete.")),
    }
    job.boot_hash = None;
    if replace(env, &prior, &job).await?.is_none() {
        return Response::error("Retry provisioned runner", 409);
    }
    let mut response = Response::from_json(&credentials)?;
    response.headers_mut().set("Cache-Control", "no-store")?;
    Ok(response)
}

/// Why DigitalOcean refused to create `what`, by its HTTP status: the likely cause for each
/// status the create treats as a refusal, never a request body or token.
pub fn refusal(what: &str, status: u16) -> String {
    refused_to(&format!("create {what}"), status, "")
}

/// [`refusal`] with DigitalOcean's own reason (its error id and message, from
/// [`provider::reason`]) when it gave one, so a refusal names the setting or limit it hit.
pub fn refusal_with(what: &str, status: u16, reason: &str) -> String {
    refused_to(&format!("create {what}"), status, reason)
}

/// Whether DigitalOcean's reason for a 403 is about the token's authorization (its scopes or
/// permissions), not the account (an outstanding balance, a lock, a verification).
fn scope_reason(reason: &str) -> bool {
    let said = reason.to_ascii_lowercase();
    ["scope", "permission", "not authorized", "unauthorized"]
        .iter()
        .any(|word| said.contains(word))
}

/// Whether DigitalOcean's reason is about the account's billing.
fn billing_reason(reason: &str) -> bool {
    let said = reason.to_ascii_lowercase();
    ["balance", "billing", "payment", "past due", "unpaid"]
        .iter()
        .any(|word| said.contains(word))
}

fn refused_to(action: &str, status: u16, reason: &str) -> String {
    // A 403 with DigitalOcean's own reason is that reason, unless it is about the token's
    // scopes: an account refused for its balance has nothing to do with the token.
    if status == 403 && !reason.is_empty() && !scope_reason(reason) {
        let next = if billing_reason(reason) {
            " Settle the DigitalOcean account's balance, then plan again."
        } else {
            ""
        };
        let said = reason.trim_end_matches('.');
        return format!("DigitalOcean refused to {action} (HTTP 403): {said}.{next}");
    }
    let cause = match status {
        401 => "the compute token is not accepted",
        403 => "the compute token lacks a create scope (block_storage, droplet or tag)",
        404 => "the region or a resource was not found",
        422 => "DigitalOcean rejected the request (a limit, quota or setting)",
        _ => "the request was invalid",
    };
    if reason.is_empty() {
        format!("DigitalOcean refused to {action} (HTTP {status}): {cause}.")
    } else {
        format!(
            "DigitalOcean refused to {action} (HTTP {status}): {cause}. DigitalOcean said: {reason}"
        )
    }
}

/// A create's answer: the new resource's id, or, on a refusal, the run's `last_error` and its
/// cleanup (with `never` clearing the attempt, since nothing was made). An unknown answer
/// leaves the run to reconcile the resource by name.
fn settle<T>(
    job: &mut Run,
    created: provider::Created<T>,
    what: &str,
    never: impl FnOnce(&mut Run),
) -> Option<T> {
    let refused = match created {
        provider::Created::Accepted(id) => return Some(id),
        provider::Created::Unknown => return None,
        provider::Created::Rejected(status) => refusal(what, status),
        provider::Created::Refused { status, reason } => refusal_with(what, status, &reason),
    };
    never(job);
    job.refused = Some(refused);
    cleanup(job, PipelineOutcome::Failed);
    None
}

fn cleanup(job: &mut Run, outcome: PipelineOutcome) {
    job.boot_hash = None;
    job.outcome = Some(outcome);
    job.stage = Stage::CleanupDroplet;
}

fn elapsed(attempted: Option<u64>, removed: Option<u64>) -> u64 {
    removed
        .zip(attempted)
        .map_or(0, |(end, start)| end.saturating_sub(start))
}

fn counts(c: &manifest::Counters) -> PipelineCounts {
    PipelineCounts {
        examined: c.files.saturating_add(c.members),
        stored: c.uploaded,
        duplicates: c.duplicates.saturating_add(c.unchanged),
        failed: c.failed,
        bytes_read: c.bytes_read,
        bytes_written: c.uploaded_bytes,
        ..PipelineCounts::default()
    }
}

fn terminal(job: &Run, time: u64) -> PipelineTerminal {
    let cost = estimated_cost(
        job.plan.usd_hourly(),
        elapsed(job.droplet_attempt_ms, job.droplet_deleted_ms),
        elapsed(job.volume_attempt_ms, job.volume_deleted_ms),
        job.plan.volume_gib,
    );
    PipelineTerminal {
        run_id: job.plan.job.run.clone(),
        started_ms: job.started_ms,
        finished_ms: time,
        outcome: job.outcome.unwrap_or(PipelineOutcome::Failed),
        cleanup: Some(Cleanup::Confirmed),
        counts: job.counts.clone().unwrap_or_default(),
        estimated_usd_micros: Some((cost * 1_000_000.0).ceil() as u64),
        reason: None,
    }
}

async fn read_report(env: &Env, host: &str, job: &Run) -> Result<Option<Report>> {
    let bytes = read_document(env, host, job, &manifest::report_key(&job.plan.job.run)).await?;
    let report: Option<Report> = bytes
        .map(|bytes| serde_json::from_slice(&bytes))
        .transpose()?;
    Ok(report
        .filter(|report| report.run == job.plan.job.run && report.dry_run == job.plan.job.dry_run))
}

/// The runner's `status.json`, when it can be read and parsed; otherwise none.
async fn read_status(env: &Env, host: &str, job: &Run) -> Option<Status> {
    let bytes = read_document(env, host, job, &manifest::status_key(&job.plan.job.run))
        .await
        .ok()??;
    serde_json::from_slice(&bytes).ok()
}

async fn step(env: &Env, host: &str, prior: &mut String, job: &mut Run) -> Result<()> {
    let time = now();
    if time >= job.deadline_ms && job.outcome.is_none() {
        cleanup(job, PipelineOutcome::TimedOut);
    }
    if job.stage == Stage::Done {
        if let Some(terminal) = &job.terminal {
            job.audit = jobs_audit::export_pipeline(
                env,
                host,
                &job.plan.job.instance,
                (&job.plan.account, &job.plan.audit_bucket),
                PipelineKind::DigitaloceanIngest,
                terminal,
            )
            .await;
            if job.audit == ExportStatus::Stored {
                job.next_ms = 0;
            }
        }
        return Ok(());
    }
    if job.outcome.is_none() && current_binding(env, &job.plan).await?.is_none() {
        job.refused = Some(
            "The approved Spaces, Data or compute scope changed after approval. Plan the run again."
                .into(),
        );
        cleanup(job, PipelineOutcome::Failed);
    }
    if job.stage == Stage::QueueDroplet && job.plan.bootstrap != plan_policy(&job.plan) {
        job.refused =
            Some("The Droplet bootstrap changed after approval. Plan the run again.".into());
        cleanup(job, PipelineOutcome::Failed);
    }
    let region = match &job.plan.job.source {
        SourceSpec::S3 { region, .. } => region.clone(),
        _ => return Err(bad("The DigitalOcean run does not have a Spaces source.")),
    };
    let target = provider::Target::new(&job.plan.job.run, &region)?;
    let computer = Computer::for_run(env, job).await?;
    let run = job.plan.job.run.clone();
    let instance = job.plan.job.instance.clone();
    if now() >= job.deadline_ms && job.outcome.is_none() {
        cleanup(job, PipelineOutcome::TimedOut);
    }
    match job.stage {
        Stage::QueueDroplet => {
            let boot = webauthn::random()?;
            let script = bootstrap_script(job, &target, host, &boot)?;
            job.stage = Stage::FindDroplet;
            job.droplet_attempt_ms = Some(time);
            job.boot_hash = Some(oauth::hash(&boot));
            let Some(armed) = replace(env, prior, job).await? else {
                return Ok(());
            };
            *prior = armed;
            let created = computer
                .call(
                    env,
                    &instance,
                    Command::LaunchDroplet {
                        run: run.clone(),
                        region: region.clone(),
                        script: script.clone(),
                        // Absent for the default size, so an older broker still launches it.
                        size: job.plan.size.as_ref().map(|size| size.slug.clone()),
                    },
                    async |pat| {
                        Ok(provider::create_droplet(
                            &FetchTransport,
                            pat,
                            &target,
                            job.plan.size_slug(),
                            &script,
                        )
                        .await)
                    },
                )
                .await
                .unwrap_or(provider::Created::Unknown);
            if let Some(id) = settle(job, created, "the Droplet", |job| {
                job.droplet_attempt_ms = None;
            }) {
                job.droplet = Some(id);
                job.stage = after_droplet(job.plan.scratch);
            }
        }
        Stage::FindDroplet => {
            if let Lookup::Found(id) = computer
                .call(
                    env,
                    &instance,
                    Command::FindDroplet {
                        run: run.clone(),
                        region: region.clone(),
                        fence: false,
                    },
                    async |pat| {
                        Ok(provider::find_droplet(&FetchTransport, pat, &target)
                            .await?
                            .into())
                    },
                )
                .await?
            {
                job.droplet = Some(id);
                job.stage = after_droplet(job.plan.scratch);
            }
        }
        Stage::QueueVolume => {
            if job.droplet.is_none() {
                return Err(bad("The ingest Droplet was not created."));
            }
            if !job.plan.scratch.is_volume() {
                // Local scratch has no volume to create.
                job.stage = Stage::Running;
                return Ok(());
            }
            job.stage = Stage::FindVolume;
            job.volume_attempt_ms = Some(time);
            let Some(armed) = replace(env, prior, job).await? else {
                return Ok(());
            };
            *prior = armed;
            let gib = job.plan.volume_gib;
            let created = computer
                .call(
                    env,
                    &instance,
                    Command::CreateVolume {
                        run: run.clone(),
                        region: region.clone(),
                        gib,
                    },
                    async |pat| {
                        Ok(provider::create_volume(&FetchTransport, pat, &target, gib).await)
                    },
                )
                .await
                .unwrap_or(provider::Created::Unknown);
            if let Some(id) = settle(job, created, "the scratch volume", |job| {
                job.volume_attempt_ms = None;
            }) {
                job.volume = Some(id);
                job.stage = Stage::AttachVolume;
            }
        }
        Stage::FindVolume => {
            if let Lookup::Found(volume) = computer
                .call(
                    env,
                    &instance,
                    Command::FindVolume {
                        run: run.clone(),
                        region: region.clone(),
                        fence: false,
                    },
                    async |pat| {
                        Ok(provider::find_volume(&FetchTransport, pat, &target)
                            .await?
                            .into())
                    },
                )
                .await?
            {
                job.volume = Some(volume);
                job.stage = Stage::AttachVolume;
            }
        }
        Stage::AttachVolume => {
            let (Some(volume), Some(droplet)) = (job.volume.clone(), job.droplet) else {
                return Err(bad("The ingest Droplet or scratch was not created."));
            };
            let attachment = computer
                .call(
                    env,
                    &instance,
                    Command::AttachVolume {
                        run: run.clone(),
                        region: region.clone(),
                        volume: volume.clone(),
                        droplet,
                    },
                    async |pat| {
                        provider::attach_volume(&FetchTransport, pat, &target, &volume, droplet)
                            .await
                    },
                )
                .await?;
            match attachment {
                provider::Attachment::Attached => job.stage = Stage::Running,
                provider::Attachment::Requested => {}
                provider::Attachment::Refused { status, reason } => {
                    job.attach_refusals = job.attach_refusals.saturating_add(1);
                    if job.attach_refusals >= ATTACH_REFUSALS {
                        job.refused =
                            Some(refused_to("attach the scratch volume", status, &reason));
                        cleanup(job, PipelineOutcome::Failed);
                    }
                }
            }
        }
        Stage::Running => {
            let report = read_report(env, host, job).await?;
            // The status is read only when the report does not end the run; an unreadable or
            // malformed status is no status, never an end.
            let status = match &report {
                Some(report) if terminal_state(report.state) => None,
                _ => read_status(env, host, job).await,
            };
            match runner(
                &run,
                job.plan.job.dry_run,
                report.as_ref(),
                status.as_ref(),
                job.runner_ending_ms,
                now(),
            ) {
                Runner::Healthy => job.runner_ending_ms = None,
                Runner::Ending { since_ms } => job.runner_ending_ms = Some(since_ms),
                Runner::Ended {
                    outcome,
                    counts,
                    error,
                } => {
                    job.counts = Some(counts);
                    job.runner_error = error;
                    cleanup(job, outcome);
                }
            }
        }
        Stage::CleanupDroplet => {
            if job.droplet.is_none() && job.droplet_attempt_ms.is_some() {
                match computer
                    .call(
                        env,
                        &instance,
                        Command::FindDroplet {
                            run: run.clone(),
                            region: region.clone(),
                            fence: true,
                        },
                        async |pat| {
                            Ok(provider::find_droplet(&FetchTransport, pat, &target)
                                .await?
                                .into())
                        },
                    )
                    .await?
                {
                    Lookup::Found(resource) => job.droplet = Some(resource),
                    Lookup::NeverCreated => job.droplet_attempt_ms = None,
                    Lookup::Unresolved => return Ok(()),
                }
            }
            if let Some(id) = job.droplet {
                if computer
                    .call(
                        env,
                        &instance,
                        Command::RemoveDroplet {
                            run: run.clone(),
                            region: region.clone(),
                            id,
                        },
                        async |pat| {
                            provider::remove_droplet(&FetchTransport, pat, &target, id).await
                        },
                    )
                    .await?
                    != provider::Removal::Absent
                {
                    return Ok(());
                }
                job.droplet_deleted_ms = Some(now());
            }
            job.stage = Stage::CleanupVolume;
        }
        Stage::CleanupVolume => {
            if job.volume.is_none() && job.volume_attempt_ms.is_some() {
                match computer
                    .call(
                        env,
                        &instance,
                        Command::FindVolume {
                            run: run.clone(),
                            region: region.clone(),
                            fence: true,
                        },
                        async |pat| {
                            Ok(provider::find_volume(&FetchTransport, pat, &target)
                                .await?
                                .into())
                        },
                    )
                    .await?
                {
                    Lookup::Found(resource) => job.volume = Some(resource),
                    Lookup::NeverCreated => job.volume_attempt_ms = None,
                    Lookup::Unresolved => return Ok(()),
                }
            }
            if let Some(id) = &job.volume {
                if computer
                    .call(
                        env,
                        &instance,
                        Command::RemoveVolume {
                            run: run.clone(),
                            region: region.clone(),
                            id: id.clone(),
                        },
                        async |pat| {
                            provider::remove_volume(&FetchTransport, pat, &target, id).await
                        },
                    )
                    .await?
                    != provider::Removal::Absent
                {
                    return Ok(());
                }
                job.volume_deleted_ms = Some(now());
            }
            if job.counts.is_none()
                && let Ok(Some(report)) = read_report(env, host, job).await
            {
                job.counts = Some(counts(&report.counters));
            }
            job.terminal = Some(terminal(job, now()));
            job.stage = Stage::Done;
            job.credential = None;
        }
        Stage::Done => {}
    }
    Ok(())
}

/// Every scheduled tick claims a bounded number of due jobs before provider I/O.
pub async fn reap(env: &Env, host: &str) -> Result<()> {
    let rows: Vec<String> =
        serde_json::from_value(directory(env, "data-ingest.droplet.pending", json!({})).await?)?;
    for raw in rows {
        let mut job: Run = serde_json::from_str(&raw)?;
        let time = now();
        job.lease_until_ms = time + 2 * MINUTE_MS;
        let Some(mut prior) = replace(env, &raw, &job).await? else {
            continue;
        };
        job.next_ms = time + MINUTE_MS;
        let stepped = step(env, host, &mut prior, &mut job).await;
        job.retrying = stepped.is_err();
        job.retry_error = stepped.err().map(|error| shown_error(&error));
        if job.retrying {
            // Never log provider bodies, identifiers from manifests, or credentials.
            worker::console_error!("A DigitalOcean ingest maintenance operation will retry");
        }
        job.lease_until_ms = 0;
        replace(env, &prior, &job).await?;
    }
    Ok(())
}
