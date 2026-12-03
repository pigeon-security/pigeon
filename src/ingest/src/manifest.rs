//! What a run is told and what it writes back (decision 13.3): the job, one manifest line per
//! file or member, the checkpoint, the status and the report, and their R2 keys under
//! `ingest/runs/{run}/`.

use serde::{Deserialize, Serialize};

use crate::archive::{Flag, Limits};
use crate::decide::{Reason, Verdict};
use crate::metrics::Kind;

/// Lines per manifest part at most.
pub const PART_LINES: usize = 5_000;
/// Bytes per manifest part at most. A listed archive's members may fill several parts: the
/// engine splits its lines across them, so no part passes this (nor the managed destination's
/// control limit), however many members it has.
pub const PART_BYTES: usize = 8 * 1024 * 1024;
/// Bytes of one manifest line (its JSON) at most: a longer one is cut by [`bound_line`].
pub const LINE_BYTES: usize = 1024 * 1024;
/// What [`bound_line`] keeps of each long text field of a line.
const FIELD_BYTES: usize = 16 * 1024;

/// Keeps a line's JSON within [`LINE_BYTES`] (only a pathological one is over it: zip names
/// run to 64 KiB, escaped several times over): its long text fields (the error, the
/// normalised name, the member's path and raw name) are cut to [`FIELD_BYTES`] each, then, if
/// it is still over, its hints and transform links are dropped. Its id, origin, hashes and
/// decision are kept. Answers its JSON.
pub fn bound_line(line: &mut ManifestLine) -> String {
    let json = |l: &ManifestLine| serde_json::to_string(l).unwrap_or_default();
    let mut text = json(line);
    if text.len() <= LINE_BYTES {
        return text;
    }
    let cut = |s: &mut String| {
        if s.len() > FIELD_BYTES {
            let mut end = FIELD_BYTES;
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            s.truncate(end);
        }
    };
    if let Some(e) = line.error.as_mut() {
        cut(e);
    }
    cut(&mut line.norm_name);
    if let Some(m) = line.member.as_mut() {
        cut(&mut m.path);
        cut(&mut m.raw_name);
    }
    text = json(line);
    if text.len() > LINE_BYTES {
        line.hints.clear();
        line.transform.clear();
        text = json(line);
    }
    text
}

/// The common job header used by manifest readers. Bucket runners still require a full JobSpec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobIdentity {
    pub run: String,
    pub instance: String,
    pub dry_run: bool,
}

/// Where a run reads from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SourceSpec {
    /// An S3-compatible bucket.
    S3 {
        /// The storage account id, such as `digitalocean:legacy`.
        account: String,
        /// Such as `https://fra1.digitaloceanspaces.com`, no trailing `/`.
        endpoint: String,
        region: String,
        bucket: String,
        /// Only keys under this prefix; empty for all.
        prefix: String,
    },
    /// A folder on the machine the runner runs on.
    Local {
        /// The account id to record, such as `local:laptop`.
        account: String,
        /// An absolute path.
        root: String,
    },
}

/// Where a run writes: the instance's R2 bucket, through R2's S3 API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestSpec {
    /// `https://{account_id}.r2.cloudflarestorage.com` (or the jurisdiction's endpoint).
    pub endpoint: String,
    pub bucket: String,
}

/// Which previously stored ZIPs to reopen instead of recording them unchanged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReopenKeptArchives {
    /// Leave stored ZIPs unchanged (the default).
    #[default]
    Off,
    /// Reopen only ZIPs flagged as not opened completely.
    Incomplete,
    /// Reopen stored ZIPs even if they were opened completely.
    All,
}

impl ReopenKeptArchives {
    fn is_off(&self) -> bool {
        *self == Self::Off
    }

    /// Check this mode against the effective archive retention setting.
    pub fn validate(self, keep_archives: bool) -> Result<(), &'static str> {
        if self == Self::All && keep_archives {
            Err("reopen_kept_archives \"all\" requires keep_archives false")
        } else {
            Ok(())
        }
    }
}

impl Serialize for ReopenKeptArchives {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Off => serializer.serialize_bool(false),
            Self::Incomplete => serializer.serialize_bool(true),
            Self::All => serializer.serialize_str("all"),
        }
    }
}

impl<'de> Deserialize<'de> for ReopenKeptArchives {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Bool(bool),
            Text(String),
        }
        match Wire::deserialize(deserializer)? {
            Wire::Bool(false) => Ok(Self::Off),
            Wire::Bool(true) => Ok(Self::Incomplete),
            Wire::Text(s) if s == "all" => Ok(Self::All),
            Wire::Text(_) => Err(serde::de::Error::custom(
                "reopen_kept_archives must be true, false, or \"all\"",
            )),
        }
    }
}

/// Everything a runner needs except its keys. Written to `job.json`; never holds a secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSpec {
    pub run: String,
    pub instance: String,
    pub source: SourceSpec,
    pub dest: DestSpec,
    /// Decide and record only; write nothing under `blobs/` or `quarantine/`.
    pub dry_run: bool,
    /// Keep a zip's own bytes as well as its members (default true). When false, a zip opened
    /// completely, every member of it stored or already held, is not written itself (verdict
    /// `not_kept`); any other zip is still kept whole (decision 13.2).
    pub keep_archives: bool,
    /// Compute SimHash for text-like files.
    pub fingerprints: bool,
    pub limits: Limits,
    /// Worker threads.
    pub threads: u32,
    /// The repository commit the runner was built from.
    pub commit: String,
    /// The approved run time: the runner stops itself, writing its checkpoint, shortly before
    /// it. None for older jobs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_minutes: Option<u64>,
    /// The stopped run this one continues, and its checkpoint, read and approved at plan time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<Resume>,
    /// Objects larger than this many bytes are not read: skipped with `too_large` and listed in
    /// the report (a live run whose destination has no multipart publisher).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_over: Option<u64>,
    /// This run is one shard of a sharded run: it takes only the keys of its shard
    /// (docs/plans/ingest-bytes.md). None for an unsharded run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shard: Option<Shard>,
    /// Only objects larger than this many bytes are taken; the rest are passed over unlisted
    /// (docs/plans/multipart-enable.md, "Picking up skipped files"). A job with it carries a
    /// [`fenced`] `resume`, so a runner that predates this field resumes after every key and
    /// does nothing, rather than copy the whole prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only_over: Option<u64>,
    /// Only these source keys are taken (sorted, distinct); the rest are passed over unlisted
    /// (docs/plans/ingest-retry.md, the failed-only pick-up). With [`JobSpec::only_over`] too, an
    /// object is taken when either takes it. Like `only_over`, a job with it carries a
    /// [`fenced`] `resume`, so a runner that predates it lists nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only_keys: Option<Vec<String>>,
    /// Read exactly these keys without listing the source. An empty set reads nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<Vec<String>>,
    /// Read and hash every object even when the index says it is unchanged (same key, ETag and
    /// size as a stored sighting; docs/plans/ingest-retry.md).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub revalidate: bool,
    /// Link each original to the pigeon-cli transform output the index holds of it, and with
    /// `skip_transformed` leave unread those with an exact link (docs/plans/transform-links.md).
    /// None for older jobs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transform_links: Option<crate::transform_links::TransformLinks>,
    /// Reopen listed ZIPs instead of recording them unchanged: `true` selects those flagged
    /// as not opened completely; `"all"` selects any stored ZIP and requires `keep_archives`
    /// false. An archive now opened completely and not kept gets [`ManifestLine::extracted`].
    /// False for older jobs.
    #[serde(default, skip_serializing_if = "ReopenKeptArchives::is_off")]
    pub reopen_kept_archives: ReopenKeptArchives,
}

/// One shard of a sharded run: the keys whose [`crate::shard::shard_of`] is `index` of `count`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Shard {
    pub index: u32,
    pub count: u32,
    /// The approved run this shard belongs to.
    pub parent: String,
}

/// The `after_key` above every real key (byte order): a runner resuming after it lists nothing.
pub const FENCE: &str = "\u{10FFFF}\u{10FFFF}\u{10FFFF}\u{10FFFF}";

/// The resume of an [`JobSpec::only_over`] run picking up `run`'s skipped objects: fenced, so
/// only a runner that reads `only_over` (and so starts from the beginning) does any work.
pub fn fenced(run: &str) -> Resume {
    Resume {
        run: run.to_string(),
        checkpoint: Checkpoint {
            after_key: Some(FENCE.into()),
            ..Checkpoint::default()
        },
    }
}

/// Whether `resume` is a [`fenced`] one.
pub fn is_fenced(resume: &Resume) -> bool {
    resume.checkpoint.after_key.as_deref() == Some(FENCE)
}

/// Where a continuation starts: another run's checkpoint (docs/plans/ingest-throughput.md).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resume {
    /// The run continued.
    pub run: String,
    /// Its checkpoint when the continuation was planned.
    pub checkpoint: Checkpoint,
}

impl JobSpec {
    /// Whether this run takes a listed object of `key` and `size` (`only_keys`, `only_over`):
    /// every object when it has neither.
    pub fn takes(&self, key: &str, size: u64) -> bool {
        match (&self.only_keys, self.only_over) {
            (None, None) => true,
            (Some(keys), over) => {
                keys.binary_search_by(|k| k.as_str().cmp(key)).is_ok()
                    || over.is_some_and(|min| size > min)
            }
            (None, Some(min)) => size > min,
        }
    }

    /// Whether every object after `key` is passed over: the run takes only listed keys, none
    /// of them after `key`, and no size pick-up.
    pub fn past_last_key(&self, key: &str) -> bool {
        self.only_over.is_none()
            && self
                .only_keys
                .as_ref()
                .is_some_and(|keys| keys.last().is_none_or(|last| last.as_str() <= key))
    }

    /// Whether this run picks up chosen objects from the start, so a [`fenced`] resume is not
    /// a place to resume from.
    pub fn picks_up(&self) -> bool {
        self.only_over.is_some() || self.only_keys.is_some() || self.keys.is_some()
    }

    /// When the runner started at `started_ms` should stop itself: five minutes or a tenth of
    /// the approved time before its end, whichever is less. None with no approved time.
    pub fn stop_at_ms(&self, started_ms: i64) -> Option<i64> {
        let total = i64::try_from(self.max_minutes?)
            .ok()?
            .saturating_mul(60_000);
        let margin = (total / 10).min(5 * 60_000);
        Some(started_ms.saturating_add(total - margin))
    }
}

/// Where a file or member came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub account: String,
    pub bucket: String,
    pub key: String,
    pub etag: Option<String>,
    /// The listing's size of the top-level object.
    pub listed_size: u64,
    pub modified: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail: Option<MailOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailOrigin {
    pub provider: String,
    pub mailbox: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub special_use: Vec<String>,
    #[serde(flatten)]
    pub location: MailLocation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MailLocation {
    Imap {
        uid_validity: u32,
        uid: u32,
    },
    ProtonExport {
        export_id: String,
        /// Export filenames can contain a message subject. The digest identifies the entry.
        entry_sha256: String,
    },
    Folder,
}

/// Where a member sits in its archives, outermost first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    /// The SHA-256 of the archive directly holding it.
    pub parent_sha256: String,
    /// Its normalised path in that archive.
    pub path: String,
    /// Its raw name, escaped.
    pub raw_name: String,
    /// Its index in that archive's directory.
    pub index: u64,
    /// 1 for a member of a top-level archive.
    pub depth: u32,
    /// The indexes from the top-level archive down to this one, for the line's id.
    pub chain: Vec<u64>,
}

/// A weaker metric's match, recorded and never decisive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hint {
    /// `same_name_size` or `near_text`.
    pub kind: String,
    /// The other file's SHA-256.
    pub other: String,
    /// Bits apart for `near_text`; none for `same_name_size`.
    pub score: Option<f64>,
}

/// One manifest line: one file or member and what was decided.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestLine {
    /// Stable: see [`line_id`].
    pub id: String,
    pub origin: Origin,
    pub member: Option<Member>,
    /// Empty when the bytes were not read (a skipped member).
    pub sha256: String,
    pub blake3: String,
    pub size: u64,
    pub mime: String,
    pub kind: Kind,
    pub norm_name: String,
    pub simhash: Option<String>,
    pub verdict: Verdict,
    pub reason: Reason,
    pub flags: Vec<Flag>,
    pub hints: Vec<Hint>,
    /// The key written or found, if any.
    pub r2_key: Option<String>,
    pub error: Option<String>,
    pub at_ms: i64,
    /// Why a zip was kept whole rather than opened, beside flag `not_opened`, when it is a
    /// document or package format such as a `.docx` (docs/plans/ingest-archives.md). Absent
    /// otherwise, and in older runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_opened: Option<crate::archive::NotOpened>,
    /// A listed original's links to transform outputs (docs/plans/transform-links.md), exact
    /// first. Absent when it has none, and in older runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transform: Vec<crate::transform_links::Link>,
    /// On a zip's line recorded `not_kept` with reason `extracted`, and only there: the proof
    /// that it was opened completely (docs/plans/ingest.md 13.2). Absent otherwise, and in older
    /// runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extracted: Option<Extracted>,
}

/// The proof on a `not_kept` zip's line that it was opened completely: no flag stopped its walk
/// (`unreadable`, `bomb_suspect`, `too_many_entries`, `duplicate_names`, `over_scratch`) and
/// every direct member's line (those whose `member.parent_sha256` is its SHA-256 and whose
/// `member.chain` is one longer than its own, after it in the same object's lines) ended held:
/// `upload`, `would_upload`, `duplicate`, `unchanged` or `not_kept`; none `failed`, `skipped` or
/// `conflict`, and an archive kept whole counts as held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extracted {
    /// The number of its direct members' lines, every one of them held.
    pub members: u64,
    /// Their sizes, added up.
    pub member_bytes: u64,
    /// It was stored whole by an earlier run and opened again by this one
    /// (`reopen_kept_archives`): R2 still holds its blob, at `blobs/` of its SHA-256, which
    /// nothing in this run needs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reopened: bool,
}

/// Counters of a run, in the status, checkpoint and report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counters {
    pub listed: u64,
    pub listed_bytes: u64,
    pub files: u64,
    pub members: u64,
    pub bytes_read: u64,
    pub uploaded: u64,
    pub uploaded_bytes: u64,
    pub would_upload: u64,
    pub would_upload_bytes: u64,
    pub duplicates: u64,
    pub duplicate_bytes: u64,
    pub conflicts: u64,
    pub failed: u64,
    pub skipped: u64,
    pub archives_opened: u64,
    pub archives_not_opened: u64,
    /// Objects not read because the index holds a stored sighting of the same key with the same
    /// ETag and size (docs/plans/ingest-retry.md). Absent in older runs.
    #[serde(default)]
    pub unchanged: u64,
    #[serde(default)]
    pub unchanged_bytes: u64,
    /// Zips kept whole as document or package formats (`.docx`, `.epub`, `.jar`), not opened
    /// and not counted in `archives_not_opened` (docs/plans/ingest-archives.md). Absent in
    /// older runs.
    #[serde(default)]
    pub containers_kept: u64,
    /// Archives opened completely and not written themselves, in a run that does not keep
    /// archives (verdict `not_kept`), and their bytes. Absent in older runs.
    #[serde(default)]
    pub archives_not_kept: u64,
    #[serde(default)]
    pub archives_not_kept_bytes: u64,
    /// Originals linked to a transform output by their own name (docs/plans/transform-links.md).
    /// These five are absent in older runs and in runs without `transform_links`.
    #[serde(default)]
    pub transform_exact: u64,
    /// Originals whose only links are ambiguous (a collision name).
    #[serde(default)]
    pub transform_ambiguous: u64,
    /// Originals not read because they have an exact link (`skip_transformed`): also counted in
    /// `skipped`.
    #[serde(default)]
    pub transform_skipped: u64,
    #[serde(default)]
    pub transform_skipped_bytes: u64,
    /// Originals of a kind pigeon-cli transformed with no transform output found.
    #[serde(default)]
    pub transform_none: u64,
}

/// Where a run can resume from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// The next manifest part's number.
    pub seq: u64,
    /// Every listing key at or below this one is finished.
    pub after_key: Option<String>,
    pub counters: Counters,
    /// The listed object whose lines the last parts stopped inside (an archive with more
    /// members than a part takes): not finished, and not in `counters`. A run resuming here
    /// records it again whole, opening its archives even though R2 now holds them, into new
    /// parts. Absent otherwise, and in older runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inside: Option<String>,
}

/// A run's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Starting,
    Listing,
    Running,
    Done,
    Failed,
    Stopped,
}

/// `status.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub run: String,
    pub state: RunState,
    pub dry_run: bool,
    pub counters: Counters,
    pub started_ms: i64,
    pub updated_ms: i64,
    /// Bytes read per second over the run.
    pub read_rate: f64,
    /// Seconds left, when the listing is complete.
    pub eta_s: Option<u64>,
    pub last_error: Option<String>,
    /// Where this session's time went (docs/plans/ingest-bytes.md); absent in older runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timings: Option<crate::timing::Timings>,
    /// What this session is doing now, objects not yet recorded included
    /// (docs/plans/ingest-stall.md); absent in older runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<Activity>,
    /// The runner's last log lines, on a failed run: no object names, no secrets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log: Vec<String>,
}

impl Status {
    /// A failure before the engine has started tracking source progress.
    pub fn startup_failed(
        run: &str,
        dry_run: bool,
        started_ms: i64,
        updated_ms: i64,
        error: &str,
    ) -> Self {
        Self {
            run: run.into(),
            state: RunState::Failed,
            dry_run,
            counters: Counters::default(),
            started_ms,
            updated_ms,
            read_rate: 0.0,
            eta_s: None,
            last_error: Some(error.into()),
            timings: None,
            activity: None,
            log: Vec::new(),
        }
    }
}

/// A run's live progress (docs/plans/ingest-stall.md). The counters move only as objects are
/// recorded in listing order; these move as bytes do, so a giant file at the head of the order
/// still shows the run is alive.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    /// Bytes read from the source to be hashed this session, for objects recorded or not (a
    /// hash-only read of an object larger than the spool included).
    pub bytes_read: u64,
    /// Bytes handed to uploads this session (from the spool, memory, or a verified re-read of
    /// the source).
    pub bytes_sent: u64,
    /// Bytes of archive members inflated into the spool this session; absent in older runs.
    #[serde(default)]
    pub bytes_extracted: u64,
    /// Objects holding a worker's resources: being read, waiting for a decision, uploading.
    pub in_flight: u64,
    /// The large ones among them.
    pub large_in_flight: u64,
    /// Objects between listing and recording.
    pub backlog: u64,
    /// When bytes last moved or an object was last recorded (ms since the epoch).
    pub progress_ms: i64,
}

/// `report.json`, written at the end.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub run: String,
    pub state: RunState,
    pub dry_run: bool,
    pub counters: Counters,
    /// Count per flag, by its snake-case name.
    pub flags: Vec<(Flag, u64)>,
    /// At most 200 each.
    pub conflicts: Vec<ManifestLine>,
    pub failures: Vec<ManifestLine>,
    pub not_opened: Vec<ManifestLine>,
    /// The SHA-256 values seen most often in this run, with their count and size, at most 50.
    pub top_duplicates: Vec<(String, u64, u64)>,
    pub started_ms: i64,
    pub finished_ms: i64,
    /// Objects listed and bytes read a second in this session, for later estimates.
    #[serde(default)]
    pub files_per_s: f64,
    #[serde(default)]
    pub bytes_per_s: f64,
    /// The run this one continues, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continues: Option<String>,
    /// Objects skipped as larger than the run takes, at most 200.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub too_large: Vec<ManifestLine>,
    /// The run stopped because its write budget was spent; continue it with a new grant.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub budget_spent: bool,
    /// Where this session's time went (docs/plans/ingest-bytes.md); absent in older runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timings: Option<crate::timing::Timings>,
    /// Why a `failed` run ended (docs/plans/ingest-stall.md): its counters are what it had
    /// recorded by then, and its checkpoint stays valid for a continuation. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Report {
    /// The report of a run failed from outside its engine (the stall watchdog), from its last
    /// status: its counters and timings, `failed` with `error`, at `now_ms`. The lists are
    /// empty: only the engine keeps them.
    pub fn failed_from(status: &Status, now_ms: i64, error: &str) -> Self {
        let elapsed = now_ms.saturating_sub(status.started_ms);
        let rate = |n: u64| {
            if elapsed > 0 {
                n as f64 * 1000.0 / elapsed as f64
            } else {
                0.0
            }
        };
        Self {
            run: status.run.clone(),
            state: RunState::Failed,
            dry_run: status.dry_run,
            counters: status.counters.clone(),
            flags: Vec::new(),
            conflicts: Vec::new(),
            failures: Vec::new(),
            not_opened: Vec::new(),
            top_duplicates: Vec::new(),
            started_ms: status.started_ms,
            finished_ms: now_ms,
            files_per_s: rate(status.counters.listed),
            bytes_per_s: rate(status.counters.bytes_read),
            continues: None,
            too_large: Vec::new(),
            budget_spent: false,
            timings: status.timings.clone(),
            error: Some(error.to_string()),
        }
    }
}

/// `ingest/runs/{run}/`.
pub fn run_prefix(run: &str) -> String {
    format!("ingest/runs/{run}/")
}

/// The key of `job.json`.
pub fn job_key(run: &str) -> String {
    format!("{}job.json", run_prefix(run))
}

/// The key of manifest part `seq`.
pub fn part_key(run: &str, seq: u64) -> String {
    format!("{}manifest/{seq:08}.jsonl", run_prefix(run))
}

/// The key of `checkpoint.json`.
pub fn checkpoint_key(run: &str) -> String {
    format!("{}checkpoint.json", run_prefix(run))
}

/// The key of `status.json`.
pub fn status_key(run: &str) -> String {
    format!("{}status.json", run_prefix(run))
}

/// The key of `report.json`.
pub fn report_key(run: &str) -> String {
    format!("{}report.json", run_prefix(run))
}

/// The key a conflicting file is copied aside to.
pub fn quarantine_key(run: &str, sha256: &str) -> String {
    format!("quarantine/{run}/{sha256}")
}

/// A line's stable id: the SHA-256 hex of account, bucket, key and the member chain, so a
/// line written twice is one sighting.
pub fn line_id(origin: &Origin, chain: &[u64]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for part in [&origin.account, &origin.bucket, &origin.key] {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part.as_bytes());
    }
    for i in chain {
        h.update(i.to_be_bytes());
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// A run id: `{yyyymmdd}-{provider}-{name}-{bucket}-{6 hex}`, lowercased, at most 96
/// characters of `a-z0-9-`. `account` is such as `digitalocean:legacy`; `day` is `yyyymmdd`;
/// `nonce` gives the hex.
pub fn run_id(day: &str, account: &str, bucket: &str, nonce: u32) -> String {
    let raw = format!(
        "{day}-{}-{bucket}-{:06x}",
        account.replace(':', "-"),
        nonce & 0xff_ffff
    );
    let mut s: String = raw
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    if s.len() > 96 {
        // Retain the nonce, since long source names can otherwise collide on the same day.
        s.truncate(89);
        s.push_str(&format!("-{:06x}", nonce & 0xff_ffff));
    }
    s
}
