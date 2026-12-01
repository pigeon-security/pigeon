//! Where a run's time goes (docs/plans/ingest-bytes.md): time, count and bytes per stage,
//! summed over threads, with a cheap latency histogram for the per-object stages. Atomic
//! counters only, so workers record without a lock or an allocation.

use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// A stage of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// One listing page.
    List,
    /// `Source::open` to the response headers: signing and the provider's time to first byte.
    SourceOpen,
    /// Reading an object's body.
    SourceRead,
    /// Writing to the disk spool.
    SpoolWrite,
    /// SHA-256, BLAKE3 and the kind sniff.
    Hash,
    /// Existence checks.
    Lookup,
    /// `Dest::put_blob`: the round trip and the transfer.
    Upload,
    /// Manifest parts, checkpoints, status and report writes.
    Control,
    /// The coordinator waiting for workers with room in its window.
    CoordinatorWait,
    /// The coordinator waiting with its in-flight window full.
    WindowFull,
    /// The coordinator waiting with its backlog full: every object listed behind the oldest
    /// unfinished one is decided and waits to be recorded in order
    /// (docs/plans/ingest-head-of-line.md).
    HeadBlocked,
    /// An archive's walk extracting and hashing its members, once per archive opened, with
    /// the members' bytes (docs/plans/ingest-archives.md).
    ArchiveWalk,
    /// An archive's walk waiting: for room for another member, or for whether to open a
    /// nested zip.
    ArchiveWait,
    /// Acquiring a signed source URL, including any queue wait and signing request.
    SourceUrlAcquire,
    /// Waiting for another batch or a bounded signing slot.
    SourceSignerWait,
    /// An actual Data Worker signing RPC, measured once per request.
    SourceSigningRpc,
    /// Source URL acquisitions satisfied by a URL already returned by a signer.
    SourceUrlCacheHit,
    /// A provider GET through receipt of its response headers.
    SourceProviderHeaders,
    /// Provider response headers through the first successful body read.
    SourceFirstBody,
}

const STAGES: usize = 19;

/// A high-water mark of a run (docs/plans/ingest-head-of-line.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Peak {
    /// Large objects (over one multipart part) staged or uploading at once.
    LargeInFlight,
    /// Objects held between listing and recording (the backlog).
    Backlog,
    /// Archive members extracted and not yet finished (waiting for their decision or
    /// uploading).
    MembersInFlight,
    /// Bytes reserved in the disk spool at once (docs/plans/ingest-stall.md, spool admission).
    SpoolReserved,
}

const PEAKS: usize = 4;

impl Stage {
    fn index(self) -> usize {
        self as usize
    }

    /// The histogram slot of a per-object stage.
    fn histogram(self) -> Option<usize> {
        match self {
            Stage::SourceOpen => Some(0),
            Stage::Lookup => Some(1),
            Stage::Upload => Some(2),
            Stage::SourceUrlAcquire => Some(3),
            Stage::SourceSignerWait => Some(4),
            Stage::SourceSigningRpc => Some(5),
            Stage::SourceProviderHeaders => Some(6),
            Stage::SourceFirstBody => Some(7),
            _ => None,
        }
    }
}

/// Upper bounds of the latency buckets, in milliseconds; one more bucket holds the rest.
const BOUNDS_MS: [u64; 15] = [
    1, 2, 5, 10, 20, 50, 100, 200, 500, 1_000, 2_000, 5_000, 10_000, 30_000, 60_000,
];
const BUCKETS: usize = BOUNDS_MS.len() + 1;

/// The live counters of one run session.
pub struct Stages {
    count: [AtomicU64; STAGES],
    us: [AtomicU64; STAGES],
    bytes: [AtomicU64; STAGES],
    histogram: [[AtomicU64; BUCKETS]; 8],
    peaks: [AtomicU64; PEAKS],
}

impl Default for Stages {
    fn default() -> Self {
        Self::new()
    }
}

impl Stages {
    pub fn new() -> Self {
        Self {
            count: std::array::from_fn(|_| AtomicU64::new(0)),
            us: std::array::from_fn(|_| AtomicU64::new(0)),
            bytes: std::array::from_fn(|_| AtomicU64::new(0)),
            histogram: std::array::from_fn(|_| std::array::from_fn(|_| AtomicU64::new(0))),
            peaks: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    /// Raises `peak` to `value` if it is higher.
    pub fn peak(&self, peak: Peak, value: u64) {
        self.peaks[peak as usize].fetch_max(value, Ordering::Relaxed);
    }

    /// Records one pass of `stage` that took `us` microseconds over `bytes` bytes.
    pub fn add(&self, stage: Stage, us: u64, bytes: u64) {
        let i = stage.index();
        self.count[i].fetch_add(1, Ordering::Relaxed);
        self.us[i].fetch_add(us, Ordering::Relaxed);
        self.bytes[i].fetch_add(bytes, Ordering::Relaxed);
        if let Some(h) = stage.histogram() {
            let ms = us / 1000;
            let b = BOUNDS_MS
                .iter()
                .position(|bound| ms < *bound)
                .unwrap_or(BOUNDS_MS.len());
            self.histogram[h][b].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Adds time to `stage` without counting a pass (time spent waiting, in slices).
    pub fn wait(&self, stage: Stage, us: u64) {
        self.us[stage.index()].fetch_add(us, Ordering::Relaxed);
    }

    /// Adds time and bytes to `stage` without counting a pass (one pass's work, in slices).
    pub fn extend(&self, stage: Stage, us: u64, bytes: u64) {
        let i = stage.index();
        self.us[i].fetch_add(us, Ordering::Relaxed);
        self.bytes[i].fetch_add(bytes, Ordering::Relaxed);
    }

    fn time(&self, stage: Stage) -> StageTime {
        let i = stage.index();
        let (p50_ms, p95_ms) = match stage.histogram() {
            Some(h) => {
                let counts: Vec<u64> = self.histogram[h]
                    .iter()
                    .map(|c| c.load(Ordering::Relaxed))
                    .collect();
                (percentile(&counts, 0.50), percentile(&counts, 0.95))
            }
            None => (None, None),
        };
        StageTime {
            count: self.count[i].load(Ordering::Relaxed),
            ms: self.us[i].load(Ordering::Relaxed) / 1000,
            bytes: self.bytes[i].load(Ordering::Relaxed),
            p50_ms,
            p95_ms,
        }
    }

    pub fn managed_source(&self) -> ManagedSourceTimings {
        ManagedSourceTimings {
            url_acquire: self.time(Stage::SourceUrlAcquire),
            signer_wait: self.time(Stage::SourceSignerWait),
            signing_rpc: self.time(Stage::SourceSigningRpc),
            url_cache_hits: self.time(Stage::SourceUrlCacheHit).count,
            provider_headers: self.time(Stage::SourceProviderHeaders),
            first_body: self.time(Stage::SourceFirstBody),
        }
    }

    /// What the counters say now, for a session of `elapsed_ms` of a job of `threads` run on
    /// `workers` worker threads.
    pub fn snapshot(&self, threads: u32, workers: u32, elapsed_ms: u64) -> Timings {
        let mut t = Timings {
            threads,
            workers,
            elapsed_ms,
            list: self.time(Stage::List),
            source_open: self.time(Stage::SourceOpen),
            managed_source: None,
            source_retries: SourceRetries::default(),
            destination_retries: SourceRetries::default(),
            source_read: self.time(Stage::SourceRead),
            spool_write: self.time(Stage::SpoolWrite),
            hash: self.time(Stage::Hash),
            lookup: self.time(Stage::Lookup),
            upload: self.time(Stage::Upload),
            control: self.time(Stage::Control),
            coordinator_wait: self.time(Stage::CoordinatorWait),
            window_full: self.time(Stage::WindowFull),
            head_blocked: self.time(Stage::HeadBlocked),
            archive_walk: self.time(Stage::ArchiveWalk),
            archive_wait: self.time(Stage::ArchiveWait),
            members_in_flight_max: self.peaks[Peak::MembersInFlight as usize]
                .load(Ordering::Relaxed),
            large_in_flight_max: self.peaks[Peak::LargeInFlight as usize].load(Ordering::Relaxed),
            backlog_max: self.peaks[Peak::Backlog as usize].load(Ordering::Relaxed),
            spool_reserved_max: self.peaks[Peak::SpoolReserved as usize].load(Ordering::Relaxed),
            parts_in_flight_max: 0,
            worker_busy_share: 0.0,
            bottleneck: String::new(),
        };
        let stages = [
            ("source_open", t.source_open.ms),
            ("source_read", t.source_read.ms),
            ("spool_write", t.spool_write.ms),
            ("hash", t.hash.ms),
            ("upload", t.upload.ms),
            ("archive_walk", t.archive_walk.ms),
        ];
        let busy: u64 = stages.iter().map(|(_, ms)| ms).sum();
        let capacity = u64::from(workers.max(1)).saturating_mul(elapsed_ms);
        if capacity > 0 {
            t.worker_busy_share = busy as f64 / capacity as f64;
        }
        if let Some((name, ms)) = stages.iter().max_by_key(|(_, ms)| *ms)
            && *ms > 0
        {
            t.bottleneck = (*name).to_string();
        }
        t
    }
}

/// The upper bound, in milliseconds, of the bucket holding the `q` quantile; none when empty.
fn percentile(counts: &[u64], q: f64) -> Option<f64> {
    let total: u64 = counts.iter().sum();
    if total == 0 {
        return None;
    }
    let want = ((total as f64) * q).ceil().max(1.0) as u64;
    let mut seen = 0;
    for (i, c) in counts.iter().enumerate() {
        seen += c;
        if seen >= want {
            let bound = BOUNDS_MS
                .get(i)
                .copied()
                .unwrap_or(2 * BOUNDS_MS[BOUNDS_MS.len() - 1]);
            return Some(bound as f64);
        }
    }
    None
}

/// One stage's totals: passes, milliseconds summed over threads, bytes, and for per-object
/// stages the bucket bounds of the median and 95th percentile latency.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StageTime {
    pub count: u64,
    pub ms: u64,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p50_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_ms: Option<f64>,
}

impl StageTime {
    /// Bytes a second while in this stage, per thread (`bytes / ms`).
    pub fn bytes_per_s(&self) -> f64 {
        if self.ms == 0 {
            0.0
        } else {
            self.bytes as f64 * 1000.0 / self.ms as f64
        }
    }

    fn merge(&mut self, other: &StageTime) {
        self.count += other.count;
        self.ms += other.ms;
        self.bytes += other.bytes;
        // Percentiles do not add: keep the worse of the two.
        self.p50_ms = max_opt(self.p50_ms, other.p50_ms);
        self.p95_ms = max_opt(self.p95_ms, other.p95_ms);
    }
}

fn max_opt(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// Breakdown of managed-source opens; intervals deliberately overlap the aggregate
/// source-open measurement and must not be counted twice in worker utilisation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ManagedSourceTimings {
    pub url_acquire: StageTime,
    pub signer_wait: StageTime,
    pub signing_rpc: StageTime,
    pub url_cache_hits: u64,
    pub provider_headers: StageTime,
    pub first_body: StageTime,
}

impl ManagedSourceTimings {
    fn merge(&mut self, other: &Self) {
        self.url_acquire.merge(&other.url_acquire);
        self.signer_wait.merge(&other.signer_wait);
        self.signing_rpc.merge(&other.signing_rpc);
        self.url_cache_hits += other.url_cache_hits;
        self.provider_headers.merge(&other.provider_headers);
        self.first_body.merge(&other.first_body);
    }
}

/// Source reads tried again after a throttling or transient answer (an HTTP 503, 429 or S3
/// `SlowDown`, a 500, 502 or 504, or a connection that failed before any byte of the body), as
/// the source counts them. Absent from `status.json` while all are zero.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRetries {
    /// Reads tried again.
    #[serde(default)]
    pub retries: u64,
    /// Of those, the ones after a throttling answer (503, 429, `SlowDown`).
    #[serde(default)]
    pub throttled: u64,
    /// Milliseconds the retrying reads waited, summed over threads.
    #[serde(default)]
    pub wait_ms: u64,
    /// Reads that still failed once their tries or their wait were spent: each failed its file.
    #[serde(default)]
    pub gave_up: u64,
}

impl SourceRetries {
    pub fn is_zero(&self) -> bool {
        *self == Self::default()
    }

    fn merge(&mut self, other: &Self) {
        self.retries += other.retries;
        self.throttled += other.throttled;
        self.wait_ms += other.wait_ms;
        self.gave_up += other.gave_up;
    }
}

/// `timings` in `status.json` and `report.json`: this session's stages.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Timings {
    pub threads: u32,
    /// Worker threads run: more than `threads` when small objects may use extra ones
    /// (docs/plans/ingest-fast-small.md, slice 2b). `worker_busy_share` is over these.
    #[serde(default)]
    pub workers: u32,
    pub elapsed_ms: u64,
    pub list: StageTime,
    pub source_open: StageTime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_source: Option<ManagedSourceTimings>,
    /// Source reads tried again after a throttling or transient answer.
    #[serde(default, skip_serializing_if = "SourceRetries::is_zero")]
    pub source_retries: SourceRetries,
    /// Managed-destination writes tried again after a busy or transient Data Worker answer (a
    /// 503 `run write budget is busy`, Cloudflare's 1102, another 5xx, a failure in transit),
    /// counted as `source_retries` are. Absent while all are zero.
    #[serde(default, skip_serializing_if = "SourceRetries::is_zero")]
    pub destination_retries: SourceRetries,
    pub source_read: StageTime,
    pub spool_write: StageTime,
    pub hash: StageTime,
    pub lookup: StageTime,
    pub upload: StageTime,
    pub control: StageTime,
    pub coordinator_wait: StageTime,
    pub window_full: StageTime,
    /// The coordinator waiting with its backlog full behind the oldest unfinished object.
    #[serde(default)]
    pub head_blocked: StageTime,
    /// Archives' walks extracting and hashing members (docs/plans/ingest-archives.md).
    #[serde(default)]
    pub archive_walk: StageTime,
    /// Archives' walks waiting for room or for a nested zip's answer.
    #[serde(default)]
    pub archive_wait: StageTime,
    /// The most archive members extracted and not yet finished at once.
    #[serde(default)]
    pub members_in_flight_max: u64,
    /// The most large objects (over one multipart part) staged or uploading at once.
    #[serde(default)]
    pub large_in_flight_max: u64,
    /// The most objects held between listing and recording at once.
    #[serde(default)]
    pub backlog_max: u64,
    /// The most bytes reserved in the disk spool at once (docs/plans/ingest-stall.md, spool
    /// admission).
    #[serde(default)]
    pub spool_reserved_max: u64,
    /// The most multipart parts uploading at once, as the destination counts them.
    #[serde(default)]
    pub parts_in_flight_max: u64,
    /// The worker stages' summed time over `threads × elapsed_ms`.
    pub worker_busy_share: f64,
    /// The worker stage that took the most time, if any.
    pub bottleneck: String,
}

impl Timings {
    /// Adds another session's or shard's timings (threads and elapsed add up, percentiles keep
    /// the worse).
    pub fn merge(&mut self, other: &Timings) {
        self.threads += other.threads;
        self.workers += other.workers;
        self.elapsed_ms = self.elapsed_ms.max(other.elapsed_ms);
        for (a, b) in [
            (&mut self.list, &other.list),
            (&mut self.source_open, &other.source_open),
            (&mut self.source_read, &other.source_read),
            (&mut self.spool_write, &other.spool_write),
            (&mut self.hash, &other.hash),
            (&mut self.lookup, &other.lookup),
            (&mut self.upload, &other.upload),
            (&mut self.control, &other.control),
            (&mut self.coordinator_wait, &other.coordinator_wait),
            (&mut self.window_full, &other.window_full),
            (&mut self.head_blocked, &other.head_blocked),
            (&mut self.archive_walk, &other.archive_walk),
            (&mut self.archive_wait, &other.archive_wait),
        ] {
            a.merge(b);
        }
        if let Some(managed) = &other.managed_source {
            self.managed_source
                .get_or_insert_with(Default::default)
                .merge(managed);
        }
        self.source_retries.merge(&other.source_retries);
        self.destination_retries.merge(&other.destination_retries);
        // Shards run at once: their peaks add up.
        self.large_in_flight_max += other.large_in_flight_max;
        self.backlog_max += other.backlog_max;
        self.members_in_flight_max += other.members_in_flight_max;
        self.spool_reserved_max += other.spool_reserved_max;
        self.parts_in_flight_max += other.parts_in_flight_max;
        if self.bottleneck.is_empty() {
            self.bottleneck = other.bottleneck.clone();
        }
    }
}
