//! Signed Data Worker operations and the credential-free status of a Cloudflare ingest runner.

use serde::{Deserialize, Serialize};

use crate::manifest::Counters;
use crate::protocol::StartRequest;

pub const TERMINAL_PATH: &str = "/internal/data-ingest/backblaze-terminal";
pub const READY_PATH: &str = "/ingest/ready";
pub const STATUS_PATH: &str = "/ingest/status";
pub const MAX_RUNTIME_MS: i64 = 24 * 3_600_000;
/// Less than the standard-4 container's disk so the binary, filesystem and runtime have room.
pub const SPOOL_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// The ready reply's field, and its value, for a Data Worker that passes a source run grant
/// ([`Start::managed_source`]) into its Container.
pub const GRANTED_SOURCE: (&str, u64) = ("granted_source", 1);

/// Reviewed runner image and the Git revision used to build that image.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Runtime {
    pub image: String,
    pub revision: String,
}

impl Runtime {
    pub fn valid_for(&self, account: &str) -> bool {
        valid_image(&self.image, account) && valid_revision(&self.revision)
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Start {
    #[serde(flatten)]
    pub request: StartRequest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_destination: Option<crate::managed_destination::Destination>,
    /// A linked account's source binding. The start envelope carries only this reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owned_source: Option<crate::source_credentials::Reference>,
    /// A run grant for a source the owning Data Worker reads on the runner's behalf (a
    /// Scaleway connection, docs/plans/scaleway-on-container.md): the runner lists and fetches
    /// through signed single-object URLs and never holds the provider key. A Data Worker that
    /// predates this ignores it; the platform checks [`GRANTED_SOURCE`] in its ready reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_source: Option<crate::source_credentials::RunnerSource>,
    /// The exact revision approved by the operator and configured on the Worker deployment.
    /// Absent on historical requests to a manually deployed Data Worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub report_to_jobs: bool,
}

impl Start {
    /// Only a matching Backblaze source can be opened by this Container.
    pub fn owns_backblaze_source(&self, bound: &crate::source_credentials::Bound) -> bool {
        self.owned_source.as_ref() == Some(&bound.reference)
            && self.managed_source.is_none()
            && self.request.source_keys.is_empty()
            && self.request.dest_keys.is_empty()
            && self.managed_destination.is_some()
            && self.report_to_jobs
            && bound.provider == "backblaze"
            && bound.owner.is_none()
            && matches!(
                &self.request.job.source,
                crate::manifest::SourceSpec::S3 { account, endpoint, bucket, region, prefix }
                if account.starts_with("backblaze:")
                    && bound.endpoint().as_ref() == Some(endpoint)
                    && bound.bucket == *bucket && bound.region == *region
                    && prefix.starts_with(&bound.prefix)
                    && prefix.len() <= 1024 && !prefix.chars().any(char::is_control)
            )
    }

    /// Whether `grant` (authenticated by the Data Worker) is a run grant this Container may
    /// carry: a Scaleway S3 source at its regional endpoint, the grant for this very job's
    /// instance, run and prefix, the Worker's managed destination at the same origin, no keys in
    /// the envelope, and the run reporting to Jobs (docs/plans/scaleway-on-container.md).
    pub fn grants_scaleway_source(&self, grant: &crate::source_credentials::RunGrant) -> bool {
        let job = &self.request.job;
        self.owned_source.is_none()
            && self.request.source_keys.is_empty()
            && self.request.dest_keys.is_empty()
            && self.report_to_jobs
            && matches!(
                (&self.managed_source, &self.managed_destination),
                (Some(source), Some(dest)) if source.origin == dest.origin
                    && crate::managed_destination::valid_origin(&source.origin)
            )
            && grant.instance == job.instance
            && grant.run == job.run
            && matches!(
                &job.source,
                crate::manifest::SourceSpec::S3 { account, endpoint, region, prefix, .. }
                if account.starts_with("scaleway:")
                    && crate::scaleway::valid_region(region)
                    && *endpoint == format!("https://s3.{region}.scw.cloud")
                    && grant.prefix == *prefix
                    && crate::source_credentials::valid_read_path(prefix)
            )
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Terminal {
    pub run: String,
    pub started_ms: i64,
    pub finished_ms: i64,
    pub outcome: Outcome,
    pub counters: Counters,
    /// The run's last error, from its status (docs/plans/ingest-stall.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// The runner's last log lines, on a failed run: no object names, no secrets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalNotice {
    pub instance: String,
    pub terminal: Terminal,
}

/// How long a runner that writes its status every 30 s may go without writing it before its
/// Durable Object fails the run: longer than the runner's own stall watchdog
/// ([`crate::watch::STALL_MS`]), which ends the run with a clearer reason while it can write.
pub const STALE_MS: i64 = 20 * 60_000;

/// Why a run whose container still runs counts as stuck at `now_ms`, if it does: its status says
/// it runs, was written by a runner that writes it on a timer (it carries `activity`), and is
/// older than [`STALE_MS`]. An older runner writes its status only as objects are recorded, so a
/// giant file legitimately silences it; it is never judged this way (docs/plans/ingest-stall.md).
pub fn stale(status: &crate::manifest::Status, now_ms: i64) -> Option<String> {
    use crate::manifest::RunState;
    let quiet = now_ms.saturating_sub(status.updated_ms);
    (status.activity.is_some()
        && matches!(status.state, RunState::Running | RunState::Listing)
        && quiet > STALE_MS)
        .then(|| {
            format!(
                "the runner stopped writing its status for {} min; its container was stopped",
                quiet / 60_000
            )
        })
}

/// Most log lines a terminal record carries, so a notice stays within the Jobs callback's 8 KiB.
pub const TERMINAL_LOG_LINES: usize = 10;

/// The last [`TERMINAL_LOG_LINES`] of a failed status's log, for its terminal record.
pub fn terminal_log(log: &[String]) -> Vec<String> {
    log[log.len().saturating_sub(TERMINAL_LOG_LINES)..]
        .iter()
        .map(|line| line.chars().take(crate::watch::LOG_CHARS).collect())
        .collect()
}

pub fn valid_run(run: &str) -> bool {
    (1..=96).contains(&run.len())
        && run
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn valid_revision(revision: &str) -> bool {
    revision.len() == 40
        && revision
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// A pinned runner and the approved job both identify the complete Git commit.
pub fn check_runner_revision(built: Option<&str>, approved: &str) -> Result<(), String> {
    if valid_revision(approved) && built == Some(approved) {
        return Ok(());
    }
    fn shown(revision: Option<&str>) -> &str {
        match revision {
            None | Some("unknown") => "unknown",
            Some(revision)
                if (7..=40).contains(&revision.len())
                    && revision
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')) =>
            {
                revision
            }
            Some(_) => "<invalid revision>",
        }
    }
    Err(format!(
        "runner revision {} does not match approved revision {}. Rebuild with PIGEON_COMMIT set to the full 40-character lowercase Git commit hash.",
        shown(built),
        shown(Some(approved))
    ))
}

pub fn valid_deadline(started_ms: i64, deadline_ms: i64) -> bool {
    deadline_ms > started_ms && deadline_ms.saturating_sub(started_ms) <= MAX_RUNTIME_MS
}

/// The runner image must be content-addressed in the approved account's registry.
pub fn valid_image(image: &str, account: &str) -> bool {
    if account.len() != 32 || !account.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let prefix = format!("registry.cloudflare.com/{account}/pigeon-ingest-runner@sha256:");
    image.strip_prefix(&prefix).is_some_and(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    })
}
