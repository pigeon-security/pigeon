//! One run, start to end (decision 13): list the source in key order, read each object once
//! into the spool while hashing, open zips, decide each file against R2, copy what is new,
//! and write manifest parts, checkpoints, the status and the report. Resumes from the last
//! checkpoint. Implemented over traits, so the runner gives it HTTPS and a spool directory and
//! the smoke suite gives it memory.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::admission::{Admission, Admitted, Ticket};
use crate::archive::{Budget, Container, Entry, Flag, NotOpened, NotOpenedReason, Zip, classify};
use crate::decide::{Head, Lookup, Reason, Verdict, decide};
use crate::manifest::{
    Checkpoint, Counters, Extracted, Hint, JobSpec, ManifestLine, Member, Origin, PART_BYTES,
    PART_LINES, Report, RunState, SourceSpec, Status, bound_line, checkpoint_key, line_id,
    part_key, quarantine_key, report_key, status_key,
};
use crate::metrics::{Hasher, Kind, Metrics, hamming, normalise};
use crate::timing::{Peak, Stage, Stages};
use crate::transform_links::{Found, Link, Policy, Strength, strength};
use crate::unchanged::Known;
use crate::{Error, blob_key};

/// One listed object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Object {
    pub key: String,
    pub size: u64,
    pub etag: Option<String>,
    pub modified: Option<String>,
}

/// One page of a listing, in key order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Page {
    pub objects: Vec<Object>,
    /// Pass back as `token` for the next page; none at the end.
    pub next: Option<String>,
}

/// What a run reads from. Read-only by construction: it has no write method.
pub trait Source: Sync {
    /// One page of objects after `after` (exclusive; ListObjectsV2 `start-after`), or the page
    /// `token` continues. Keys come in ascending byte order.
    fn list(&self, after: Option<&str>, token: Option<&str>) -> Result<Page, Error>;
    /// Metadata for this exact key, or `None` when the source has no such object.
    fn head_object(&self, _key: &str) -> Result<Option<Object>, Error> {
        Err(Error::NotBuilt("source HEAD"))
    }
    /// The object's bytes, streamed.
    fn open(&self, key: &str) -> Result<Box<dyn Read + Send>, Error>;
    /// Diagnostics provided by sources with separate URL-signing and download phases.
    fn managed_source_timings(&self) -> Option<crate::timing::ManagedSourceTimings> {
        None
    }
    /// The reads this source tried again after a throttling or transient answer. None by
    /// default.
    fn source_retries(&self) -> crate::timing::SourceRetries {
        crate::timing::SourceRetries::default()
    }
    /// The object's bytes from `offset` on, streamed: how a read that stalled or broke part way
    /// through a large object carries on (docs/plans/ingest-stall.md). A source without ranged
    /// reads answers [`Error::NotBuilt`] past offset 0, and such a read starts over instead.
    fn open_at(&self, key: &str, offset: u64) -> Result<Box<dyn Read + Send>, Error> {
        if offset == 0 {
            self.open(key)
        } else {
            Err(Error::NotBuilt("ranged source reads"))
        }
    }
}

/// Where a run writes: the instance's R2 bucket.
pub trait Dest: Sync {
    /// The object at `key`: its length and `sha256`/`blake3` metadata, or none.
    fn head(&self, key: &str) -> Result<Option<Head>, Error>;
    /// [`Dest::head`] for many keys at once, in order: a hint the engine may use in place of one
    /// HEAD per blob. The default asks one at a time.
    fn head_many(&self, keys: &[String]) -> Result<Vec<Option<Head>>, Error> {
        keys.iter().map(|k| self.head(k)).collect()
    }
    /// Writes `size` bytes from `body` at `key` with `metrics` as metadata
    /// (`x-amz-meta-sha256`, `-blake3`, `-size`, `-mime`); a single PUT also sends
    /// `x-amz-checksum-sha256`, larger ones go multipart. The body may fail its read at the end
    /// when the bytes do not match `metrics` (see [`Verify`]): the write must then not complete.
    /// The write is create-only: when `key` already holds the same blob it answers
    /// [`Error::Exists`] and leaves it.
    fn put_blob(
        &self,
        key: &str,
        body: &mut dyn Read,
        size: u64,
        metrics: &Metrics,
    ) -> Result<(), Error>;
    /// What the index knows of the top-level objects `keys` of source (`account`, `bucket`), in
    /// order: a hint for skipping unchanged objects unread (docs/plans/ingest-retry.md). The
    /// default knows nothing, so every object is read.
    fn known_sources(
        &self,
        _account: &str,
        _bucket: &str,
        keys: &[String],
    ) -> Result<Vec<Option<Known>>, Error> {
        Ok(vec![None; keys.len()])
    }
    /// The transform outputs the index holds among the candidates of each of `keys` (the run's
    /// own source), in order (docs/plans/transform-links.md). The default has no index: an
    /// error, so nothing is linked and every object is read.
    fn transform_links(&self, _keys: &[String]) -> Result<Vec<Vec<Found>>, Error> {
        Err(Error::Dest("transform links are not available".into()))
    }
    /// The most multipart parts it has had uploading at once, for the run's timings. None
    /// counted by default.
    fn parts_in_flight_max(&self) -> u64 {
        0
    }
    /// The writes it tried again after a busy or transient answer, for the run's timings. None
    /// by default.
    fn destination_retries(&self) -> crate::timing::SourceRetries {
        crate::timing::SourceRetries::default()
    }
    /// Writes a small object (a manifest part, a checkpoint, the status, the report).
    fn put_object(&self, key: &str, body: &[u8], content_type: &str) -> Result<(), Error>;
    /// Reads a small object, or none.
    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, Error>;
}

/// A spooled file: written once, then rewound and read (and seeked, for zips).
pub trait SpoolFile: Read + Write + Seek + Send {}
impl<T: Read + Write + Seek + Send> SpoolFile for T {}

/// Where files wait between reading and writing.
pub trait Spool: Sync {
    /// A new empty spool file, removed when dropped.
    fn create(&self) -> Result<Box<dyn SpoolFile>, Error>;
    /// Bytes still free.
    fn free_bytes(&self) -> u64;
    /// The most bytes the spool can hold at once, now: its budget, within the real free space
    /// of its disk (what its own files hold counted as free) less a safety margin. Files are
    /// admitted against it before they are written (docs/plans/ingest-stall.md, spool
    /// admission). A listed object larger than this is hashed while streaming and read a second
    /// time to copy, never spooled or opened (flag `over_spool`); an archive member larger than
    /// this fails unread. By default what is free now.
    fn capacity(&self) -> u64 {
        self.free_bytes()
    }
    /// The largest object staged in memory rather than in a spool file (1 MiB by default).
    fn memory_limit(&self) -> u64 {
        MEMORY_BYTES
    }
    /// The most bytes staged in memory at once; past it objects go to spool files. Unbounded by
    /// default (the memory limit and the in-flight window bound it).
    fn memory_budget(&self) -> u64 {
        u64::MAX
    }
}

/// The time, given, so runs are reproducible in tests.
pub trait Clock: Sync {
    fn now_ms(&self) -> i64;
    /// A monotonic clock in microseconds, for stage timings only (docs/plans/ingest-bytes.md).
    /// By default the wall clock's milliseconds.
    fn now_us(&self) -> u64 {
        u64::try_from(self.now_ms())
            .unwrap_or(0)
            .saturating_mul(1000)
    }
    /// Waits `ms` milliseconds before a control write is tried again. No wait by default, so
    /// tests run at once; the runner sleeps.
    fn pause(&self, _ms: u64) {}
}

/// A reader that hashes what passes and fails at its end when the bytes do not have the
/// expected SHA-256 and size: guards a second read of a source object. A stream longer than
/// expected fails as soon as it passes the expected size.
pub struct Verify<R: Read> {
    inner: R,
    expected: Metrics,
    sha: Sha256,
    seen: u64,
}

impl<R: Read> Verify<R> {
    /// Wraps `inner`, expecting `expected`'s size and SHA-256.
    pub fn new(inner: R, expected: Metrics) -> Self {
        Self {
            inner,
            expected,
            sha: Sha256::new(),
            seen: 0,
        }
    }
}

impl<R: Read> Read for Verify<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.sha.update(&buf[..n]);
            self.seen += n as u64;
            if self.seen > self.expected.size {
                return Err(std::io::Error::other(
                    "the source is longer than when it was hashed",
                ));
            }
            return Ok(n);
        }
        if self.seen != self.expected.size {
            return Err(std::io::Error::other(
                "the source is shorter than when it was hashed",
            ));
        }
        let got = hex(&self.sha.clone().finalize());
        if !got.eq_ignore_ascii_case(&self.expected.sha256) {
            return Err(std::io::Error::other(
                "the source changed since it was hashed",
            ));
        }
        Ok(0)
    }
}

/// Lowercase hex of `bytes`.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What a run is given.
pub struct Run<'a> {
    pub job: &'a JobSpec,
    pub source: &'a dyn Source,
    pub dest: &'a dyn Dest,
    pub spool: &'a dyn Spool,
    pub clock: &'a dyn Clock,
    /// Set to stop: the run finishes its files in flight, writes its checkpoint and status
    /// (`stopped`) and returns.
    pub stop: &'a AtomicBool,
    /// Where the run's live progress, status and log lines are kept for a watchdog
    /// (docs/plans/ingest-stall.md); none for one of the run's own.
    pub watch: Option<Arc<crate::watch::Watch>>,
}

/// A reader that counts the bytes passing through it as sent to an upload.
struct Sent<'s, R: Read + ?Sized> {
    inner: &'s mut R,
    watch: &'s crate::watch::Watch,
    clock: &'s dyn Clock,
}

impl<R: Read + ?Sized> Read for Sent<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.watch.sent(n as u64, self.clock.now_ms());
        }
        Ok(n)
    }
}

/// A writer that counts the bytes an archive member inflates as the run's progress: a walk
/// extracting a large member from the spool reads no source byte, and must not look stalled
/// (docs/plans/ingest-stall.md).
struct Extracting<'s, W: Write + ?Sized> {
    inner: &'s mut W,
    watch: &'s crate::watch::Watch,
    clock: &'s dyn Clock,
}

impl<W: Write + ?Sized> Write for Extracting<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        if n > 0 {
            self.watch.extracted(n as u64, self.clock.now_ms());
        }
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Runs `f`, answering a panic inside it as an error naming `what`, so one thread's panic fails
/// one file instead of leaving the coordinator waiting for it forever
/// (docs/plans/ingest-stall.md).
fn unpanicked<T>(what: &str, f: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err(Error::Io(format!("{what} stopped unexpectedly"))))
}

/// A source stream that keeps less than this many bytes coming in [`SLOW_WINDOW_MS`] has
/// stalled: a connection that trickles a few bytes now and then never trips a read timeout, and
/// a giant file read that way holds the run for hours (docs/plans/ingest-stall.md).
pub const SLOW_MIN_BYTES: u64 = 1024 * 1024;
/// The window [`SLOW_MIN_BYTES`] is counted over.
pub const SLOW_WINDOW_MS: i64 = 120_000;

/// Times one source read of an object may carry on from where it broke before it fails.
pub const RESUMES: u32 = 8;

/// One object's bytes from the source, [`Paced`], carrying on from the byte it reached
/// ([`Source::open_at`]) when the stream fails, stalls or ends early, up to [`RESUMES`] times.
/// The bytes it gives are the object's from the start, in order, whatever broke between them.
struct Resuming<'s> {
    source: &'s dyn Source,
    key: &'s str,
    size: u64,
    clock: &'s dyn Clock,
    watch: &'s crate::watch::Watch,
    exact: bool,
    inner: Paced<'s, Box<dyn Read + Send>>,
    offset: u64,
    resumes: u32,
    /// Where the stream in use began: a read carries on only once it got past it.
    opened_at: u64,
}

impl<'s> Resuming<'s> {
    fn open(
        r: &'s Run<'_>,
        watch: &'s crate::watch::Watch,
        key: &'s str,
        size: u64,
    ) -> Result<Self, Error> {
        Ok(Self {
            source: r.source,
            key,
            size,
            clock: r.clock,
            watch,
            exact: r.job.keys.is_some(),
            inner: Paced::new(r.source.open(key)?, r.clock),
            offset: 0,
            resumes: 0,
            opened_at: 0,
        })
    }

    /// Opens the rest of the object after `why`, or answers `why` when it cannot: when the
    /// stream in use brought nothing (a source failing at once is the read's retries' to handle,
    /// a whole read again), when the object is all read, or after [`RESUMES`].
    fn resume(&mut self, why: std::io::Error) -> std::io::Result<()> {
        if self.resumes >= RESUMES || self.offset >= self.size || self.offset <= self.opened_at {
            return Err(why);
        }
        match self.source.open_at(self.key, self.offset) {
            Ok(stream) => {
                self.resumes += 1;
                let detail = if self.exact {
                    String::new()
                } else {
                    format!(
                        ": {}",
                        crate::managed_destination::safe_detail(&why.to_string())
                    )
                };
                self.watch.log(&format!(
                    "a source read of a {}-byte file carries on from byte {} after a read error{detail}",
                    self.size, self.offset
                ));
                self.inner = Paced::new(stream, self.clock);
                self.opened_at = self.offset;
                Ok(())
            }
            // No ranged reads, or the reopen failed: the read fails and is tried again whole.
            Err(_) => Err(why),
        }
    }
}

impl Read for Resuming<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            match self.inner.read(buf) {
                Ok(0) if self.offset < self.size && !buf.is_empty() => {
                    self.resume(std::io::Error::other(
                        "the source stream ended before the object did",
                    ))?;
                }
                Ok(n) => {
                    self.offset += n as u64;
                    return Ok(n);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => self.resume(e)?,
            }
        }
    }
}

/// A source stream that fails once it brings less than [`SLOW_MIN_BYTES`] in
/// [`SLOW_WINDOW_MS`] spent waiting on it, so the read is tried again (the object reopened) or
/// the file fails, instead of trickling forever. Only time inside the source's reads counts: a
/// reader paused by its consumer (a multipart upload waiting for room) is not slow.
pub struct Paced<'p, R: Read> {
    inner: R,
    clock: &'p dyn Clock,
    waited_ms: i64,
    bytes: u64,
}

impl<'p, R: Read> Paced<'p, R> {
    pub fn new(inner: R, clock: &'p dyn Clock) -> Self {
        Self {
            inner,
            clock,
            waited_ms: 0,
            bytes: 0,
        }
    }
}

impl<R: Read> Read for Paced<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let before = self.clock.now_ms();
        let n = self.inner.read(buf)?;
        self.waited_ms += self.clock.now_ms().saturating_sub(before);
        self.bytes += n as u64;
        if self.waited_ms >= SLOW_WINDOW_MS {
            if self.bytes < SLOW_MIN_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "the source read stalled: {} bytes in {} s",
                        self.bytes,
                        self.waited_ms / 1000
                    ),
                ));
            }
            self.waited_ms = 0;
            self.bytes = 0;
        }
        Ok(n)
    }
}

/// How many times a failed read, hash or write is tried again before the file is `Failed`.
/// There is no back-off: the clock only tells the time.
const RETRIES: u32 = 3;
/// Seconds of clock time between two status writes at most.
const STATUS_EVERY_MS: i64 = 30_000;
/// Most entries kept in the in-run hint tables, so memory stays bounded.
const HINT_CAP: usize = 200_000;
/// Most SimHashes compared against each new one (the scan is linear).
const SIM_CAP: usize = 20_000;
/// Most entries in the duplicate-group table.
const DUP_CAP: usize = 200_000;
/// Most rows in each report list.
const LIST_CAP: usize = 200;
/// SimHash distance, in bits, that counts as `near_text`.
const NEAR_BITS: u32 = 3;
/// Read buffer size.
const BUF: usize = 64 * 1024;
/// Files up to this size are staged in memory rather than in the spool, unless the spool says
/// otherwise ([`Spool::memory_limit`]).
pub const MEMORY_BYTES: u64 = 1024 * 1024;
/// Objects holding a worker's resources (being read, read and waiting for their decision, or
/// uploading) per worker thread: the in-flight window.
const WINDOW_PER_THREAD: usize = 4;
/// Objects held between listing and recording (the backlog) per worker thread. Most of them are
/// decided and only wait to be recorded in listing order behind a slow upload, which costs a
/// few hundred bytes each, so the backlog is far wider than the window
/// (docs/plans/ingest-head-of-line.md).
const BACKLOG_PER_THREAD: usize = 256;
/// Most objects in the backlog.
const MAX_BACKLOG: usize = 65_536;
/// Objects over this size are large: they go multipart, take long to upload, and hold a spool
/// file and part buffers while they do.
pub const LARGE_BYTES: u64 = crate::immutable_multipart::PART_BYTES;
/// Most large objects staged or uploading at once.
const MAX_LARGE: usize = 8;
/// Most worker threads.
pub const MAX_THREADS: usize = 256;
/// Objects up to this size are small: reading and uploading one is a few round trips and
/// almost no bytes, so its time is latency, not CPU, memory or bandwidth.
pub const SMALL_BYTES: u64 = 256 * 1024;
/// Worker threads the parallel engine runs per job thread, up to [`MAX_THREADS`]. The job's
/// `threads` bound the objects over [`SMALL_BYTES`] in flight as before; the extra threads only
/// add room for small ones, so a stretch of tiny files keeps more round trips in flight
/// (docs/plans/ingest-fast-small.md, slice 2b).
const SMALL_BURST: usize = 4;

/// Worker threads the engine runs for a job of `threads` ([`SMALL_BURST`]); one when serial.
pub fn workers(threads: u32) -> usize {
    let threads = (threads as usize).min(MAX_THREADS);
    if threads > 1 {
        (threads * SMALL_BURST).clamp(threads, MAX_THREADS)
    } else {
        1
    }
}
/// Most blob keys in one batched existence check.
const HEAD_BATCH: usize = 500;
/// Unsent objects looked at for reading ahead while the oldest waits for spool room.
const READ_AHEAD_SCAN: usize = 4096;
/// Most existence-check threads (and batches in flight) of the parallel engine.
const MAX_LOOKUPS: usize = 8;
/// Failed index lookups in a row after which a run stops asking (an older Data Worker, or no
/// index), and reads every object as before.
const INDEX_STRIKES: u32 = 3;

/// What every thread of a run shares: the stage timings and the bytes staged in memory.
struct Shared {
    stages: Stages,
    memory: Arc<AtomicU64>,
    /// Index lookups that failed in a row.
    index_strikes: AtomicU32,
    /// Transform-link lookups that failed in a row.
    link_strikes: AtomicU32,
    /// The transform links of listed objects not yet recorded, by key: an entry (possibly empty)
    /// for each object of a transformable kind whose lookup answered
    /// (docs/plans/transform-links.md).
    links: Mutex<HashMap<String, Vec<Link>>>,
    /// Live progress, status and log lines (docs/plans/ingest-stall.md).
    watch: Arc<crate::watch::Watch>,
    /// Disk spool reservations (docs/plans/ingest-stall.md, spool admission).
    admission: Arc<Admission>,
    /// The listed keys the index knows as zips an earlier run kept whole, which this run reads
    /// and opens again rather than recording them `unchanged` (`job.reopen_kept_archives`).
    reopen: Mutex<HashSet<String>>,
}

impl Shared {
    fn new(watch: Arc<crate::watch::Watch>) -> Self {
        Self {
            stages: Stages::new(),
            memory: Arc::new(AtomicU64::new(0)),
            index_strikes: AtomicU32::new(0),
            link_strikes: AtomicU32::new(0),
            links: Mutex::new(HashMap::new()),
            watch,
            admission: Admission::new(),
            reopen: Mutex::new(HashSet::new()),
        }
    }

    /// Whether listed object `key` is a zip kept whole that this run opens again.
    fn reopens(&self, key: &str) -> bool {
        self.reopen.lock().is_ok_and(|keys| keys.contains(key))
    }

    /// A spool file within `ticket`'s reservation.
    fn admitted(&self, r: &Run<'_>, ticket: Arc<Ticket>) -> Result<Box<dyn SpoolFile>, Error> {
        let file = r.spool.create()?;
        self.stages.peak(Peak::SpoolReserved, self.admission.peak());
        Ok(Box::new(Admitted::new(file, ticket)))
    }

    /// Room for an archive member of `size` declared bytes, and its spool file: waiting for
    /// room that is sure to come back when `wait` (the parallel walk), else only if it fits now.
    /// A member larger than the spool, or one whose room is held by files waiting on its walk,
    /// fails unread.
    fn member_file(
        &self,
        r: &Run<'_>,
        size: u64,
        wait: Option<&AtomicBool>,
    ) -> Result<(Box<dyn SpoolFile>, Arc<Ticket>), Error> {
        let ticket = match wait {
            Some(cancel) => {
                let waiting = r.clock.now_us();
                let got = self.admission.member(size, &|| r.spool.capacity(), cancel);
                self.stages
                    .wait(Stage::ArchiveWait, r.clock.now_us().saturating_sub(waiting));
                got
            }
            None => self.admission.try_member(size, r.spool.capacity()),
        }
        .map_err(|e| e.error())?;
        Ok((self.admitted(r, Arc::clone(&ticket))?, ticket))
    }

    /// Whether the run skips the object at `key` unread: it has an exact transform link and the
    /// job's policy is `skip_transformed`.
    fn transformed(&self, r: &Run<'_>, key: &str) -> bool {
        r.job
            .transform_links
            .as_ref()
            .is_some_and(|t| t.policy == Policy::SkipTransformed)
            && self.links.lock().is_ok_and(|links| {
                links
                    .get(key)
                    .is_some_and(|l| strength(l) == Some(Strength::Exact))
            })
    }

    /// Times `f` as one pass of `stage` over `bytes`.
    fn timed<T>(&self, r: &Run<'_>, stage: Stage, bytes: u64, f: impl FnOnce() -> T) -> T {
        let at = r.clock.now_us();
        let out = f();
        self.stages
            .add(stage, r.clock.now_us().saturating_sub(at), bytes);
        out
    }

    /// Reserves `size` bytes of the memory budget `budget`; false when they do not fit.
    fn reserve(&self, size: u64, budget: u64) -> bool {
        let mut held = self.memory.load(Ordering::SeqCst);
        loop {
            let Some(next) = held.checked_add(size).filter(|n| *n <= budget) else {
                return false;
            };
            match self
                .memory
                .compare_exchange_weak(held, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return true,
                Err(now) => held = now,
            }
        }
    }
}

/// A file staged in memory; gives its reservation back when dropped.
struct MemFile {
    cursor: Cursor<Vec<u8>>,
    held: Arc<AtomicU64>,
    reserved: u64,
}

impl Read for MemFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.cursor.read(buf)
    }
}

impl Write for MemFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.cursor.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Seek for MemFile {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.cursor.seek(to)
    }
}

impl Drop for MemFile {
    fn drop(&mut self) {
        self.held.fetch_sub(self.reserved, Ordering::SeqCst);
    }
}

/// Waits between tries of a control write (manifest part, checkpoint, status, report): about a
/// minute in all, so a Data Worker or D1 hiccup does not end a run that has hours of work in it
/// (docs/plans/ingest-bytes.md, the home-a run that ended at its 50,000th line).
const CONTROL_PAUSES_MS: [u64; 8] = [500, 1_000, 2_000, 4_000, 8_000, 15_000, 15_000, 15_000];

/// Runs a control write `f`, and when it fails again after each of [`CONTROL_PAUSES_MS`]. A spent
/// grant or an existing object answers at once.
fn retry_control<T>(
    clock: &dyn Clock,
    mut f: impl FnMut() -> Result<T, Error>,
) -> Result<T, Error> {
    let mut pauses = CONTROL_PAUSES_MS.iter();
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(e @ (Error::Exists | Error::Exhausted)) => return Err(e),
            Err(e) => match pauses.next() {
                Some(ms) => clock.pause(*ms),
                None => return Err(e),
            },
        }
    }
}

/// Runs `f` and, when it fails, again up to [`RETRIES`] more times.
fn retry<T>(mut f: impl FnMut() -> Result<T, Error>) -> Result<T, Error> {
    let mut tried = 0;
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(e @ (Error::Exists | Error::Exhausted)) => return Err(e),
            Err(e) => {
                tried += 1;
                if tried > RETRIES {
                    return Err(e);
                }
            }
        }
    }
}

/// A file or member read once: its metrics and, when it fits, its bytes in a spool file.
struct Staged {
    metrics: Metrics,
    /// Rewound to the start; none when the object was too big to spool.
    file: Option<Box<dyn SpoolFile>>,
    over_spool: bool,
    /// A zip to open: spooled, and not a document or package format.
    zip: bool,
    /// The document or package format of a zip kept whole (docs/plans/ingest-archives.md).
    container: Option<Container>,
    /// The spool reservation its file holds, to pin while it waits on a walk.
    ticket: Option<Arc<Ticket>>,
}

/// Classifies a staged file named `name` that sniffed as a zip (docs/plans/ingest-archives.md):
/// a document or package format takes its media type and kind and is kept whole; any other zip
/// is one to open. Answers `(zip, container)`; leaves the file rewound.
fn refine(
    metrics: &mut Metrics,
    file: &mut Option<Box<dyn SpoolFile>>,
    name: &str,
) -> (bool, Option<Container>) {
    let Some(f) = file.as_mut() else {
        return (false, None);
    };
    if metrics.mime != "application/zip" {
        return (false, None);
    }
    let found = match f.seek(SeekFrom::Start(0)) {
        Ok(_) => classify(f.as_mut(), name),
        Err(_) => None,
    };
    let _ = f.seek(SeekFrom::Start(0));
    match found {
        Some(c) => {
            if let Some(mime) = c.mime {
                metrics.mime = mime;
            }
            metrics.kind = if c.document {
                Kind::Document
            } else {
                Kind::Archive
            };
            (false, Some(c.container))
        }
        None => (true, None),
    }
}

/// What a decided file's type adds to its line (docs/plans/ingest-archives.md).
#[derive(Default)]
struct Fate {
    flags: Vec<Flag>,
    /// It counts as an archive not opened (`archives_not_opened`, the report's list).
    not_opened: bool,
    /// It is a zip to open now.
    open: bool,
    /// It is a document or package format, kept whole.
    note: Option<NotOpened>,
    /// A held zip opened completely and not kept: the proof ([`ManifestLine::extracted`]).
    extracted: Option<Extracted>,
}

/// The [`Fate`] of a file at `depth` with these facts, decided `verdict`: a document or package
/// format is kept whole (flag `not_opened`, not counted as a problem); a zip not already held
/// (or any zip, with `redo`) is opened, unless nested deeper than `max_depth`; another archive
/// is kept unopened.
fn fate(staged: &Staged, verdict: Verdict, depth: u32, max_depth: u32, redo: bool) -> Fate {
    let mut f = Fate::default();
    if let Some(format) = staged.container {
        f.flags.push(Flag::NotOpened);
        f.note = Some(NotOpened {
            reason: NotOpenedReason::DocumentContainer,
            format,
        });
    } else if staged.zip {
        f = zip_fate(verdict, depth, max_depth, redo);
    } else if staged.metrics.kind == Kind::Archive {
        if !staged.over_spool {
            f.flags.push(Flag::NotOpened);
        }
        f.not_opened = true;
    }
    f
}

/// The [`Fate`] of a zip to open at `depth`, decided `verdict`: opened unless R2 already held
/// it (it was opened when it was stored) or it is nested deeper than `max_depth`. With `redo`
/// (the listed object a resumed run records again, [`Checkpoint::inside`], or a zip kept whole
/// that a run with `reopen_kept_archives` opens again) a held zip is opened too.
fn zip_fate(verdict: Verdict, depth: u32, max_depth: u32, redo: bool) -> Fate {
    let mut f = Fate::default();
    if verdict == Verdict::Duplicate && !redo {
        // Not opened again.
    } else if depth > max_depth {
        f.flags.push(Flag::DepthLimit);
        f.not_opened = true;
    } else {
        f.open = true;
    }
    f
}

/// Whether a staged file decided `verdict` at `depth` is a zip whose own write waits on its
/// members: the run does not keep archives, it is to be opened (spooled, within the depth
/// limit) and it would be written (decision 13.2). One R2 already holds is not opened again,
/// as before, unless `again`: a listed zip kept whole by an earlier run that this run opens
/// again (`reopen_kept_archives`), whose fate also waits on its members, though nothing is
/// written if it is still not opened completely. A conflicting one is copied aside and opened,
/// as before.
fn holds(r: &Run<'_>, staged: &Staged, verdict: Verdict, depth: u32, again: bool) -> bool {
    !r.job.keep_archives
        && staged.zip
        && staged.file.is_some()
        && (matches!(verdict, Verdict::Upload | Verdict::WouldUpload)
            || (again && depth == 0 && verdict == Verdict::Duplicate))
        && depth <= r.job.limits.max_depth
}

/// Whether a flag on an archive's own line means it was not opened completely.
fn breaks(flag: Flag) -> bool {
    matches!(
        flag,
        Flag::Unreadable
            | Flag::BombSuspect
            | Flag::TooManyEntries
            | Flag::DuplicateNames
            | Flag::OverScratch
    )
}

/// Whether a member decided `verdict` (and written, if it was to be) is held by R2: stored,
/// already there, or an archive opened completely whose members are.
fn held_verdict(verdict: Verdict) -> bool {
    matches!(
        verdict,
        Verdict::Upload
            | Verdict::WouldUpload
            | Verdict::Duplicate
            | Verdict::Unchanged
            | Verdict::NotKept
    )
}

/// Whether the archive whose line is first in `lines` (the rest being its members, nested ones
/// included, at member chains one longer than its `chain_len` for its own) was opened
/// completely with every member held ([`held_verdict`]): then its own bytes need not be kept,
/// and the answer is the proof, its direct members counted. `reopened`: it is a zip kept whole
/// by an earlier run, opened again.
fn complete(lines: &[ManifestLine], chain_len: usize, reopened: bool) -> Option<Extracted> {
    let (own, rest) = lines.split_first()?;
    if own.flags.iter().any(|f| breaks(*f)) {
        return None;
    }
    let mut proof = Extracted {
        members: 0,
        member_bytes: 0,
        reopened,
    };
    for l in rest.iter().filter(|l| {
        l.member
            .as_ref()
            .is_some_and(|m| m.chain.len() == chain_len + 1)
    }) {
        if !held_verdict(l.verdict) {
            return None;
        }
        proof.members += 1;
        proof.member_bytes += l.size;
    }
    Some(proof)
}

/// What recording a listed object changed, for taking it back when the write budget runs out
/// before the object's own write.
struct Snapshot {
    lines: usize,
    part_bytes: usize,
    flags: BTreeMap<Flag, u64>,
    /// The lengths of the conflicts, failures, not opened and too large lists.
    lists: [usize; 4],
}

/// What is known of the file or member being handled, before its bytes are read.
struct Item<'x> {
    origin: &'x Origin,
    /// The key or member path, for its normalised name.
    name: String,
    member: Option<Member>,
    chain: Vec<u64>,
    /// Flags from the archive directory (`unsafe_path`).
    flags: Vec<Flag>,
    /// 0 for a listed object, 1 for a member of it, and so on.
    depth: u32,
    /// The size to record when the bytes were not read.
    declared: u64,
    /// The source key to read again, for a top-level object only.
    reopen: Option<&'x str>,
}

/// Where a checkpoint says the run is: the resume key and the counters at the end of a fully
/// recorded listed object, and the object after it that the parts stopped inside, if any.
#[derive(Clone, Default)]
struct Mark {
    after_key: Option<String>,
    counters: Counters,
    inside: Option<String>,
}

/// The state of one run.
struct Engine<'r, 'a> {
    r: &'r Run<'a>,
    sh: &'r Shared,
    counters: Counters,
    seq: u64,
    after_key: Option<String>,
    seen: HashSet<String>,
    /// Archives this run opened completely and did not keep (`keep_archives` false): a later
    /// sighting is `not_kept` too, not opened again.
    dropped: HashSet<String>,
    names: HashMap<(String, u64), String>,
    sims: Vec<(u64, String)>,
    lines: Vec<ManifestLine>,
    part_bytes: usize,
    /// The state after the last listed object fully recorded, and how many of `lines` it
    /// covers: the lines after them are the object being recorded.
    settled: Mark,
    settled_lines: usize,
    /// The listed object this run records again whole, opening its held zips: the checkpoint
    /// it resumed from stopped inside it ([`Checkpoint::inside`]).
    redo: Option<String>,
    flags: BTreeMap<Flag, u64>,
    conflicts: Vec<ManifestLine>,
    failures: Vec<ManifestLine>,
    not_opened: Vec<ManifestLine>,
    too_large: Vec<ManifestLine>,
    /// The write budget was spent: stop before the object that found it.
    exhausted: bool,
    dups: HashMap<String, (u64, u64)>,
    started_ms: i64,
    /// The monotonic clock when this session started, for stage timings.
    started_us: u64,
    last_status_ms: i64,
    base_read: u64,
    base_listed: u64,
    last_error: Option<String>,
    /// A manifest part or checkpoint write failed: the lines it held may be half written.
    control_failed: bool,
}

/// Whether this run takes listed object `o`: after its resume point `after`, of its shard, and
/// one it picks up (`job.only_over`, `job.only_keys`).
fn wanted(r: &Run<'_>, after: Option<&str>, o: &Object) -> bool {
    after.is_none_or(|a| o.key.as_str() > a)
        && crate::shard::takes(r.job, &o.key)
        && r.job.takes(&o.key, o.size)
}

/// The source account and bucket (or root) of the run, as its lines record them.
fn source_of(job: &JobSpec) -> (&str, &str) {
    match &job.source {
        SourceSpec::S3 {
            account, bucket, ..
        } => (account, bucket),
        SourceSpec::Local { account, root } => (account, root),
    }
}

/// The objects of `objects` the index knows unchanged (same key, ETag and size as a stored
/// sighting), by key: asked in batches, one round trip each. None when the job revalidates, or
/// after [`INDEX_STRIKES`] failed lookups in a row; a failed batch knows nothing, so its objects
/// are read as before (docs/plans/ingest-retry.md). ZIPs selected by `reopen_kept_archives`
/// go to `sh.reopen` instead, to be read and opened again.
fn known_of<'o>(
    r: &Run<'_>,
    sh: &Shared,
    objects: impl Iterator<Item = &'o Object>,
) -> HashMap<String, Known> {
    let mut out = HashMap::new();
    if r.job.revalidate {
        return out;
    }
    let asked: Vec<&Object> = objects
        .filter(|o| o.etag.as_deref().is_some_and(|e| !e.is_empty()))
        .collect();
    let (account, bucket) = source_of(r.job);
    for chunk in asked.chunks(crate::unchanged::MANY) {
        if sh.index_strikes.load(Ordering::SeqCst) >= INDEX_STRIKES {
            break;
        }
        let keys: Vec<String> = chunk.iter().map(|o| o.key.clone()).collect();
        let answer = sh.timed(r, Stage::Lookup, 0, || {
            r.dest.known_sources(account, bucket, &keys)
        });
        match answer {
            Ok(known) if known.len() == chunk.len() => {
                sh.index_strikes.store(0, Ordering::SeqCst);
                for (o, k) in chunk.iter().zip(known) {
                    let Some(k) =
                        k.filter(|k| crate::unchanged::same(k, o.etag.as_deref(), o.size))
                    else {
                        continue;
                    };
                    if k.reopens(r.job.reopen_kept_archives) {
                        if let Ok(mut keys) = sh.reopen.lock() {
                            keys.insert(o.key.clone());
                        }
                        continue;
                    }
                    out.insert(o.key.clone(), k);
                }
            }
            _ => {
                sh.index_strikes.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
    out
}

/// Looks up the transform links of `objects` that are not `known` unchanged and have candidates,
/// and keeps them in `sh.links` for their lines (docs/plans/transform-links.md): asked in
/// batches, one round trip each. Nothing when the job has no `transform_links`, or after
/// [`INDEX_STRIKES`] failed lookups in a row; a failed batch links nothing, so its objects are
/// read as before.
fn links_of<'o>(
    r: &Run<'_>,
    sh: &Shared,
    objects: impl Iterator<Item = &'o Object>,
    known: &HashMap<String, Known>,
) {
    if r.job.transform_links.is_none() {
        return;
    }
    let asked: Vec<&Object> = objects
        .filter(|o| {
            !known.contains_key(&o.key) && !crate::transform_links::candidates(&o.key).is_empty()
        })
        .collect();
    for chunk in asked.chunks(crate::transform_links::MANY) {
        if sh.link_strikes.load(Ordering::SeqCst) >= INDEX_STRIKES {
            break;
        }
        let keys: Vec<String> = chunk.iter().map(|o| o.key.clone()).collect();
        let answer = sh.timed(r, Stage::Lookup, 0, || r.dest.transform_links(&keys));
        match answer {
            Ok(found) if found.len() == chunk.len() => {
                sh.link_strikes.store(0, Ordering::SeqCst);
                if let Ok(mut links) = sh.links.lock() {
                    for (key, f) in keys.into_iter().zip(found) {
                        let l = crate::transform_links::links(&key, &f);
                        links.insert(key, l);
                    }
                }
            }
            _ => {
                sh.link_strikes.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
}

/// The metrics a known unchanged object records, as its first reading found them.
fn known_metrics(k: &Known) -> Metrics {
    Metrics {
        size: k.size,
        sha256: k.sha256.clone(),
        blake3: k.blake3.clone(),
        mime: k.mime.clone(),
        kind: k.kind,
        simhash: None,
    }
}

/// Whether an object of `size` bytes is more than this run writes (`job.skip_over`).
fn too_large(r: &Run<'_>, size: u64) -> bool {
    r.job.skip_over.is_some_and(|max| size > max)
}

/// The item for a listed object.
fn top_item<'x>(origin: &'x Origin, obj: &'x Object) -> Item<'x> {
    Item {
        origin,
        name: obj.key.clone(),
        member: None,
        chain: Vec::new(),
        flags: Vec::new(),
        depth: 0,
        declared: obj.size,
        reopen: Some(&obj.key),
    }
}

/// Hashes a spool file from its start, as progress of the run (a large member's hash pass reads
/// no source byte). Leaves it rewound.
fn hash_file(r: &Run<'_>, sh: &Shared, f: &mut dyn SpoolFile) -> Result<Metrics, Error> {
    f.seek(SeekFrom::Start(0))?;
    let mut h = Hasher::new(r.job.fingerprints);
    let mut buf = vec![0u8; BUF];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        sh.watch.moved(r.clock.now_ms());
    }
    f.seek(SeekFrom::Start(0))?;
    h.finish()
}

/// What holds a listed object's bytes while it is read, and the spool reservation of its file.
type Holder = (Option<Box<dyn SpoolFile>>, Option<Arc<Ticket>>);

/// Where a listed object is staged: in a spool file within `ticket` (the coordinator's
/// reservation); nowhere when it is larger than the spool (hashed only, `over_spool`); in memory
/// (files up to the spool's memory limit, within its memory budget); in a spool file reserved
/// now when `may_spool` and it fits now; else nowhere. Never waits for room
/// (docs/plans/ingest-stall.md, spool admission).
fn holder(
    r: &Run<'_>,
    sh: &Shared,
    size: u64,
    ticket: Option<&Arc<Ticket>>,
    may_spool: bool,
) -> Result<Holder, Error> {
    if let Some(t) = ticket {
        return Ok((Some(sh.admitted(r, Arc::clone(t))?), Some(Arc::clone(t))));
    }
    let capacity = r.spool.capacity();
    if size > capacity {
        // Larger than the spool: hashed only, and read again to copy.
        return Ok((None, None));
    }
    if size <= r.spool.memory_limit() && sh.reserve(size, r.spool.memory_budget()) {
        let file = MemFile {
            cursor: Cursor::new(Vec::with_capacity(size as usize)),
            held: Arc::clone(&sh.memory),
            reserved: size,
        };
        return Ok((Some(Box::new(file)), None));
    }
    if may_spool && let Some(t) = sh.admission.try_listed(size, capacity) {
        return Ok((Some(sh.admitted(r, Arc::clone(&t))?), Some(t)));
    }
    Ok((None, None))
}

/// Reads one object once into where [`holder`] stages it, while hashing. The same bytes are
/// hashed and kept whichever holds them.
fn stage(
    r: &Run<'_>,
    sh: &Shared,
    key: &str,
    size: u64,
    ticket: Option<&Arc<Ticket>>,
    may_spool: bool,
) -> Result<Staged, Error> {
    let (mut spool_file, ticket) = holder(r, sh, size, ticket, may_spool)?;
    let on_disk = ticket.is_some();
    let opened = r.clock.now_us();
    let mut src = Resuming::open(r, &sh.watch, key, size)?;
    let mut at = r.clock.now_us();
    sh.stages
        .add(Stage::SourceOpen, at.saturating_sub(opened), 0);
    let mut h = Hasher::new(r.job.fingerprints);
    let mut buf = vec![0u8; BUF];
    let (mut read_us, mut hash_us, mut write_us, mut total) = (0u64, 0u64, 0u64, 0u64);
    loop {
        let n = src
            .read(&mut buf)
            .map_err(|e| Error::Source(e.to_string()))?;
        let read = r.clock.now_us();
        read_us += read.saturating_sub(at);
        if n == 0 {
            break;
        }
        total += n as u64;
        sh.watch.read(n as u64, r.clock.now_ms());
        h.update(&buf[..n]);
        let hashed = r.clock.now_us();
        hash_us += hashed.saturating_sub(read);
        if let Some(f) = spool_file.as_mut() {
            f.write_all(&buf[..n])?;
        }
        at = r.clock.now_us();
        write_us += at.saturating_sub(hashed);
    }
    if let Some(f) = spool_file.as_mut() {
        f.seek(SeekFrom::Start(0))?;
    }
    let finishing = r.clock.now_us();
    let metrics = h.finish()?;
    hash_us += r.clock.now_us().saturating_sub(finishing);
    sh.stages.add(Stage::SourceRead, read_us, total);
    sh.stages.add(Stage::Hash, hash_us, total);
    if on_disk {
        sh.stages.add(Stage::SpoolWrite, write_us, total);
    }
    let mut metrics = metrics;
    let (zip, container) = refine(&mut metrics, &mut spool_file, key);
    Ok(Staged {
        metrics,
        over_spool: spool_file.is_none(),
        file: spool_file,
        zip,
        container,
        ticket,
    })
}

/// Writes the bytes of a staged file to `key`, from its spool file or a verified re-read.
fn put(
    r: &Run<'_>,
    sh: &Shared,
    key: &str,
    file: &mut Option<Box<dyn SpoolFile>>,
    metrics: &Metrics,
    reopen: Option<&str>,
) -> Result<(), Error> {
    let watch = sh.watch.as_ref();
    retry(|| match file.as_mut() {
        Some(f) => {
            f.seek(SeekFrom::Start(0))?;
            let mut body = Sent {
                inner: f.as_mut(),
                watch,
                clock: r.clock,
            };
            sh.timed(r, Stage::Upload, metrics.size, || {
                r.dest.put_blob(key, &mut body, metrics.size, metrics)
            })
        }
        None => {
            // Larger than the spool: read the source again, checked against the size and
            // SHA-256 the first read found (docs/plans/ingest-stall.md, slice b).
            let src_key = reopen.ok_or_else(|| Error::Io("no source to copy from".into()))?;
            let src = Resuming::open(r, watch, src_key, metrics.size)?;
            let mut v = Verify::new(src, metrics.clone());
            let mut body = Sent {
                inner: &mut v,
                watch,
                clock: r.clock,
            };
            sh.timed(r, Stage::Upload, metrics.size, || {
                r.dest.put_blob(key, &mut body, metrics.size, metrics)
            })
        }
    })
}

/// Whether a listed object may be sent to be read, as far as the spool goes.
enum Admit {
    /// It needs no room reserved now.
    Free,
    /// Room reserved for it.
    Reserved(Arc<Ticket>),
    /// It waits for room the objects before it hold.
    Wait,
}

/// A blob's existence, as the destination answers it, for the coordinator's decisions.
type Answer = Result<Option<Head>, Error>;

/// Existence checks for first-seen SHA-256s, batched when there are several: a failed batch
/// falls back to one check each, so every hash gets its own answer.
fn look_up(r: &Run<'_>, sh: &Shared, shas: Vec<String>) -> Vec<(String, Answer)> {
    if shas.len() >= 2 {
        let keys: Vec<String> = shas.iter().map(|sha| blob_key(sha)).collect();
        let heads = sh.timed(r, Stage::Lookup, 0, || r.dest.head_many(&keys));
        if let Ok(heads) = heads
            && heads.len() == shas.len()
        {
            return shas.into_iter().zip(heads.into_iter().map(Ok)).collect();
        }
    }
    shas.into_iter()
        .map(|sha| {
            let key = blob_key(&sha);
            let answer = retry(|| sh.timed(r, Stage::Lookup, 0, || r.dest.head(&key)));
            (sha, answer)
        })
        .collect()
}

/// An existence-check thread: answers batches until the coordinator hangs up.
fn looker(
    r: &Run<'_>,
    sh: &Shared,
    batches: &Mutex<mpsc::Receiver<Vec<String>>>,
    done: mpsc::Sender<Done>,
    cancel: &AtomicBool,
) {
    loop {
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        let batch = match batches.lock() {
            Ok(rx) => rx.recv(),
            Err(_) => return,
        };
        let Ok(batch) = batch else { return };
        // A panic answers every hash of the batch with an error, so none is waited for forever.
        let answers = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            look_up(r, sh, batch.clone())
        }))
        .unwrap_or_else(|_| {
            batch
                .into_iter()
                .map(|sha| {
                    let e = Error::Io("an existence check stopped unexpectedly".into());
                    (sha, Err(e))
                })
                .collect()
        });
        if done.send(Done::Looked { answers }).is_err() {
            return;
        }
    }
}

/// Which upload a result is for: a listed object's, or an archive member's (its archive's
/// sequence number and its place among the archive's events).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PutId {
    Top(u64),
    Member(u64, usize),
}

impl PutId {
    /// The listed object's sequence number (the archive's, for a member).
    fn seq(self) -> u64 {
        match self {
            PutId::Top(seq) | PutId::Member(seq, _) => seq,
        }
    }
}

/// A walk's answer for a nested zip: its file to open, or none to keep it unopened.
type Opening = Option<Box<dyn SpoolFile>>;

/// Work for a worker thread of the parallel engine.
enum Task {
    /// Read and hash a listed object: into the spool reservation `ticket` when the coordinator
    /// made one, else into memory or, when `may_spool`, a spool file if there is room now.
    Stage {
        seq: u64,
        key: String,
        size: u64,
        ticket: Option<Arc<Ticket>>,
        may_spool: bool,
    },
    /// Upload a decided blob; `keep` sends the file back with the result (a zip that may be
    /// opened).
    Put {
        id: PutId,
        key: String,
        file: Option<Box<dyn SpoolFile>>,
        metrics: Metrics,
        reopen: Option<String>,
        keep: bool,
    },
    /// Walk an archive (docs/plans/ingest-archives.md): extract and hash its members in
    /// directory order, nested archives included, and send them to be decided.
    Walk {
        seq: u64,
        file: Box<dyn SpoolFile>,
        parent_sha: String,
        answers: mpsc::Receiver<Opening>,
    },
}

/// What a worker thread finished.
enum Done {
    Staged {
        seq: u64,
        result: Result<Staged, Error>,
    },
    Put {
        id: PutId,
        result: Result<(), Error>,
        /// The file, when the task kept it.
        file: Option<Box<dyn SpoolFile>>,
    },
    /// Existence answers for a batch of first-seen SHA-256s.
    Looked { answers: Vec<(String, Answer)> },
    /// One step of the walk of listed archive `seq`, in walk order.
    Walk { seq: u64, event: Box<WalkEvent> },
}

/// A member as the walk found it: what its line needs besides the decision.
#[derive(Clone)]
struct MemberItem {
    name: String,
    member: Member,
    chain: Vec<u64>,
    /// Flags from the archive directory (`unsafe_path`).
    flags: Vec<Flag>,
    depth: u32,
    declared: u64,
}

impl MemberItem {
    /// The item of this member of a listed object from `origin`.
    fn item<'x>(&self, origin: &'x Origin) -> Item<'x> {
        Item {
            origin,
            name: self.name.clone(),
            member: Some(self.member.clone()),
            chain: self.chain.clone(),
            flags: self.flags.clone(),
            depth: self.depth,
            declared: self.declared,
            reopen: None,
        }
    }
}

/// One step of an archive's walk, in the order [`Engine::open_zip`] takes them. Each `Skip`,
/// `Fail` and `Staged` is one line; lines are numbered from 1 in walk order, the listed
/// archive's own line being 0.
enum WalkEvent {
    /// An archive was opened (`archives_opened`).
    Opened,
    /// A flag for the line of the archive numbered `target` (`unreadable`, `bomb_suspect`,
    /// `too_many_entries`), counted as an archive not opened.
    Flag { target: usize, flag: Flag },
    /// A member not read, with the flags saying why.
    Skip { item: MemberItem, flags: Vec<Flag> },
    /// A member that could not be read or hashed.
    Fail {
        item: MemberItem,
        flags: Vec<Flag>,
        error: Error,
    },
    /// A member read and hashed, holding one of the walk's credits (a large one when
    /// `large`). When `asks`, it is a zip and the walk waits to hear whether to open it.
    Staged {
        item: MemberItem,
        staged: Staged,
        large: bool,
        asks: bool,
    },
    /// The archive whose line is numbered `target` is walked (completely or not: its flags
    /// say), and its spool file is back, to be kept whole if it must be.
    Closed {
        target: usize,
        file: Box<dyn SpoolFile>,
    },
    /// The walk is over.
    End,
}

/// Room for archive members extracted and not yet finished (waiting for their decision or
/// uploading), so a walk never runs far ahead of the uploads: at most `max`, `max_large` of
/// them over one multipart part.
struct Credits {
    held: Mutex<(usize, usize)>,
    freed: Condvar,
    max: usize,
    max_large: usize,
}

impl Credits {
    fn new(max: usize, max_large: usize) -> Self {
        Self {
            held: Mutex::new((0, 0)),
            freed: Condvar::new(),
            max: max.max(1),
            max_large: max_large.max(1),
        }
    }

    /// Waits for room for one more member; false when the run is cancelled meanwhile.
    fn acquire(&self, large: bool, cancel: &AtomicBool, stages: &Stages) -> bool {
        let Ok(mut held) = self.held.lock() else {
            return false;
        };
        loop {
            if cancel.load(Ordering::SeqCst) {
                return false;
            }
            if held.0 < self.max && (!large || held.1 < self.max_large) {
                held.0 += 1;
                if large {
                    held.1 += 1;
                }
                stages.peak(Peak::MembersInFlight, held.0 as u64);
                return true;
            }
            held = match self.freed.wait_timeout(held, Duration::from_millis(100)) {
                Ok((held, _)) => held,
                Err(_) => return false,
            };
        }
    }

    /// Gives one member's room back.
    fn release(&self, large: bool) {
        if let Ok(mut held) = self.held.lock() {
            held.0 = held.0.saturating_sub(1);
            if large {
                held.1 = held.1.saturating_sub(1);
            }
        }
        self.freed.notify_all();
    }
}

/// Room for the job's own `threads` among the [`workers`]: a read or upload of an object over
/// [`SMALL_BYTES`] holds one, so those run at most `threads` at once, as before the extra
/// workers; small ones need none. A walk needs none either (one runs at a time), so a member's
/// upload never waits on a walk holding room.
struct Gate {
    free: Mutex<usize>,
    freed: Condvar,
}

impl Gate {
    fn new(room: usize) -> Self {
        Self {
            free: Mutex::new(room.max(1)),
            freed: Condvar::new(),
        }
    }

    /// Runs `f`, holding room when `big`; none when the run is cancelled while it waits.
    fn run<T>(&self, big: bool, cancel: &AtomicBool, f: impl FnOnce() -> T) -> Option<T> {
        if !big {
            return Some(f());
        }
        {
            let mut free = self.free.lock().ok()?;
            while *free == 0 {
                if cancel.load(Ordering::SeqCst) {
                    return None;
                }
                free = self
                    .freed
                    .wait_timeout(free, Duration::from_millis(100))
                    .ok()?
                    .0;
            }
            *free -= 1;
        }
        // Given back even if `f` panics (it is caught by the caller's `unpanicked`).
        struct Back<'g>(&'g Gate);
        impl Drop for Back<'_> {
            fn drop(&mut self) {
                if let Ok(mut free) = self.0.free.lock() {
                    *free += 1;
                }
                self.0.freed.notify_one();
            }
        }
        let _back = Back(self);
        Some(f())
    }
}

/// The walk of one listed archive, on a worker thread (docs/plans/ingest-archives.md): the
/// extraction and hashing of [`Engine::open_zip`], in the same order and charging the same
/// [`Budget`], with each member sent to the coordinator to be decided instead of decided here.
struct Walker<'w, 'r, 'a> {
    r: &'r Run<'a>,
    sh: &'r Shared,
    seq: u64,
    done: &'w mpsc::Sender<Done>,
    answers: &'w mpsc::Receiver<Opening>,
    credits: &'w Credits,
    cancel: &'w AtomicBool,
    /// Lines sent so far.
    lines: usize,
}

impl Walker<'_, '_, '_> {
    /// Sends one step; false when the coordinator has hung up.
    fn send(&mut self, event: WalkEvent) -> bool {
        if matches!(
            event,
            WalkEvent::Skip { .. } | WalkEvent::Fail { .. } | WalkEvent::Staged { .. }
        ) {
            self.lines += 1;
        }
        self.done
            .send(Done::Walk {
                seq: self.seq,
                event: Box::new(event),
            })
            .is_ok()
    }

    /// Goes through the zip in `file` (the archive whose line is numbered `target`, with SHA-256
    /// `parent_sha`, at `chain` and `depth`), as [`Engine::open_zip`] does. False when the run
    /// ended under it.
    fn walk(
        &mut self,
        mut file: Box<dyn SpoolFile>,
        parent_sha: &str,
        chain: &[u64],
        depth: u32,
        target: usize,
        budget: &mut Budget,
    ) -> bool {
        self.walk_entries(file.as_mut(), parent_sha, chain, depth, target, budget)
            && self.send(WalkEvent::Closed { target, file })
    }

    /// [`Walker::walk`] over the borrowed file, before it is handed back.
    fn walk_entries(
        &mut self,
        file: &mut dyn SpoolFile,
        parent_sha: &str,
        chain: &[u64],
        depth: u32,
        target: usize,
        budget: &mut Budget,
    ) -> bool {
        let r = self.r;
        let opened = r.clock.now_us();
        let own = spooled_size(file);
        let mut zip = match Zip::open(file) {
            Ok(z) => z,
            Err(_) => {
                return self.send(WalkEvent::Flag {
                    target,
                    flag: Flag::Unreadable,
                });
            }
        };
        self.sh.stages.add(
            Stage::ArchiveWalk,
            r.clock.now_us().saturating_sub(opened),
            0,
        );
        if over_scratch(r, own, &zip) {
            // Kept whole, not opened: the run goes on.
            return self.send(WalkEvent::Flag {
                target,
                flag: Flag::OverScratch,
            });
        }
        if !self.send(WalkEvent::Opened) {
            return false;
        }
        if !r.job.keep_archives
            && zip.hides_entries()
            && !self.send(WalkEvent::Flag {
                target,
                flag: Flag::DuplicateNames,
            })
        {
            return false;
        }
        for entry in zip.entries() {
            if entry.is_dir {
                continue;
            }
            let child = member_item(&entry, parent_sha, chain, depth);
            if entry
                .flags
                .iter()
                .any(|f| matches!(f, Flag::Encrypted | Flag::Symlink))
            {
                let flags = entry.flags.clone();
                if !self.send(WalkEvent::Skip { item: child, flags }) {
                    return false;
                }
                continue;
            }
            let large = entry.declared_size > LARGE_BYTES;
            let waiting = r.clock.now_us();
            if !self.credits.acquire(large, self.cancel, &self.sh.stages) {
                return false;
            }
            self.sh
                .stages
                .wait(Stage::ArchiveWait, r.clock.now_us().saturating_sub(waiting));
            // Room in the spool for its declared size, before a byte is inflated: one larger
            // than the spool, or whose room is held by files waiting on this walk, fails unread.
            let (mut out, ticket) =
                match self
                    .sh
                    .member_file(r, entry.declared_size, Some(self.cancel))
                {
                    Ok(got) => got,
                    Err(error) => {
                        self.credits.release(large);
                        let flags = child.flags.clone();
                        if !self.send(WalkEvent::Fail {
                            item: child,
                            flags,
                            error,
                        }) {
                            return false;
                        }
                        continue;
                    }
                };
            let at = r.clock.now_us();
            let extracted = zip.extract(
                entry.index,
                budget,
                &mut Extracting {
                    inner: out.as_mut(),
                    watch: &self.sh.watch,
                    clock: r.clock,
                },
            );
            let hashed = match extracted {
                Ok(Ok(_)) => Some(retry(|| hash_file(r, self.sh, out.as_mut()))),
                _ => None,
            };
            let bytes = match &hashed {
                Some(Ok(m)) => m.size,
                _ => 0,
            };
            self.sh.stages.extend(
                Stage::ArchiveWalk,
                r.clock.now_us().saturating_sub(at),
                bytes,
            );
            let event = match (extracted, hashed) {
                (Ok(Err(flag @ (Flag::BombSuspect | Flag::TooManyEntries))), _) => {
                    self.credits.release(large);
                    // The rest of this archive is not opened.
                    return self.send(WalkEvent::Flag { target, flag });
                }
                (Ok(Err(flag)), _) => {
                    self.credits.release(large);
                    let mut flags = child.flags.clone();
                    flags.push(flag);
                    WalkEvent::Skip { item: child, flags }
                }
                (Err(error), _) | (Ok(Ok(_)), Some(Err(error))) => {
                    self.credits.release(large);
                    let flags = child.flags.clone();
                    WalkEvent::Fail {
                        item: child,
                        flags,
                        error,
                    }
                }
                (Ok(Ok(_)), Some(Ok(mut metrics))) => {
                    let mut file = Some(out);
                    let (zip_member, container) = refine(&mut metrics, &mut file, &child.name);
                    let sha = metrics.sha256.clone();
                    let (chain, depth) = (child.chain.clone(), child.depth);
                    let line = self.lines + 1;
                    if !self.send(WalkEvent::Staged {
                        item: child,
                        staged: Staged {
                            metrics,
                            file,
                            over_spool: false,
                            zip: zip_member,
                            container,
                            ticket: Some(ticket),
                        },
                        large,
                        asks: zip_member,
                    }) {
                        return false;
                    }
                    if zip_member {
                        let waiting = r.clock.now_us();
                        let answer = self.answers.recv();
                        self.sh
                            .stages
                            .wait(Stage::ArchiveWait, r.clock.now_us().saturating_sub(waiting));
                        match answer {
                            Ok(Some(nested)) => {
                                if !self.walk(nested, &sha, &chain, depth, line, budget) {
                                    return false;
                                }
                            }
                            Ok(None) => {}
                            Err(_) => return false,
                        }
                    }
                    continue;
                }
                (Ok(Ok(_)), None) => continue,
            };
            if !self.send(event) {
                return false;
            }
        }
        true
    }
}

/// The member item of `entry` in the archive with SHA-256 `parent_sha` at `chain` and `depth`.
fn member_item(entry: &Entry, parent_sha: &str, chain: &[u64], depth: u32) -> MemberItem {
    let mut chain = chain.to_vec();
    chain.push(entry.index);
    MemberItem {
        name: entry.path.clone(),
        member: Member {
            parent_sha256: parent_sha.to_string(),
            path: entry.path.clone(),
            raw_name: entry.raw_name.clone(),
            index: entry.index,
            depth: depth + 1,
            chain: chain.clone(),
        },
        chain,
        flags: entry
            .flags
            .iter()
            .copied()
            .filter(|f| *f == Flag::UnsafePath)
            .collect(),
        depth: depth + 1,
        declared: entry.declared_size,
    }
}

/// The budget of a listed archive of `compressed` bytes and the archives nested in it, which
/// share it: the job's limits, with inflated bytes in all up to the job's `max_total_bytes` (no
/// more than the spool holds) or [`crate::archive::EXPANSION_FACTOR`] times the archive's size,
/// whichever is more ([`crate::archive::Limits::for_archive`]). Each member is also admitted
/// against the spool before it is inflated, and given back once it is decided or written, so
/// the total never sits in the spool at once.
fn archive_budget(r: &Run<'_>, compressed: u64) -> Budget {
    Budget::new(r.job.limits.for_archive(compressed, r.spool.capacity()))
}

/// The size of a spool file, left rewound; 0 when it cannot be read.
fn spooled_size(file: &mut dyn SpoolFile) -> u64 {
    let size = file.seek(SeekFrom::End(0)).unwrap_or(0);
    let _ = file.seek(SeekFrom::Start(0));
    size
}

/// Whether a zip of `own` bytes cannot be walked in the spool: its own bytes, held while it is
/// walked, and its largest member, admitted before it is inflated, together are more than the
/// spool holds. Such a zip is kept whole (`over_scratch`) rather than opened, so no member of
/// it fails for want of room and its walk never waits for room that cannot come.
fn over_scratch<R: Read + Seek>(r: &Run<'_>, own: u64, zip: &Zip<R>) -> bool {
    own.saturating_add(zip.largest_member()) > r.spool.capacity()
}

/// A worker thread: takes tasks until the coordinator hangs up or cancels what is queued.
fn worker(
    r: &Run<'_>,
    sh: &Shared,
    tasks: &Mutex<mpsc::Receiver<Task>>,
    done: mpsc::Sender<Done>,
    cancel: &AtomicBool,
    credits: &Credits,
    gate: &Gate,
) {
    loop {
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        let task = match tasks.lock() {
            Ok(rx) => rx.recv(),
            Err(_) => return,
        };
        let Ok(task) = task else { return };
        let out = match task {
            Task::Stage {
                seq,
                key,
                size,
                ticket,
                may_spool,
            } => {
                // The reservation is kept across the read's tries, and given back with the task
                // (or its file) on every path.
                let Some(result) = gate.run(size > SMALL_BYTES, cancel, || {
                    retry(|| {
                        unpanicked("reading the object", || {
                            stage(r, sh, &key, size, ticket.as_ref(), may_spool)
                        })
                    })
                }) else {
                    return;
                };
                drop(ticket);
                Done::Staged { seq, result }
            }
            Task::Put {
                id,
                key,
                mut file,
                metrics,
                reopen,
                keep,
            } => {
                let Some(result) = gate.run(metrics.size > SMALL_BYTES, cancel, || {
                    unpanicked("uploading the object", || {
                        put(r, sh, &key, &mut file, &metrics, reopen.as_deref())
                    })
                }) else {
                    return;
                };
                Done::Put {
                    id,
                    result,
                    file: if keep { file } else { None },
                }
            }
            Task::Walk {
                seq,
                mut file,
                parent_sha,
                answers,
            } => {
                let mut budget = archive_budget(r, spooled_size(file.as_mut()));
                let mut walker = Walker {
                    r,
                    sh,
                    seq,
                    done: &done,
                    answers: &answers,
                    credits,
                    cancel,
                    lines: 0,
                };
                let walked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    walker.walk(file, &parent_sha, &[], 0, 0, &mut budget)
                }));
                match walked {
                    Ok(true) => {}
                    Ok(false) => return,
                    // The members walked so far stay; the archive's walk ends here, so the
                    // coordinator is not left waiting for the rest.
                    Err(_) => sh.watch.log("an archive's walk stopped unexpectedly"),
                }
                Done::Walk {
                    seq,
                    event: Box::new(WalkEvent::End),
                }
            }
        };
        if done.send(out).is_err() {
            return;
        }
    }
}

const HEAD_MISSING: &str = "the exact source object is missing";
const HEAD_MISMATCH: &str = "source HEAD returned a different object";
const HEAD_FAILED: &str = "source HEAD failed";

/// An object to ingest, or an exact key whose HEAD failed before it could be read.
struct Candidate {
    object: Object,
    head_error: Option<Error>,
}

/// The next page of candidates and what the index knows of its unchanged objects.
type Listed = Result<(Vec<Candidate>, HashMap<String, Known>), Error>;

/// The source of candidates. Only a listing run has a provider cursor.
struct Input<'a> {
    after: Option<&'a str>,
    exact: Option<std::vec::IntoIter<&'a str>>,
    token: Option<String>,
    done: bool,
}

impl<'a> Input<'a> {
    fn new(job: &'a JobSpec, after: Option<&'a str>) -> Self {
        let exact = job.keys.as_ref().map(|keys| {
            let mut keys: Vec<&str> = keys
                .iter()
                .map(String::as_str)
                .filter(|key| after.is_none_or(|a| *key > a) && crate::shard::takes(job, key))
                .collect();
            keys.sort_unstable();
            keys.dedup();
            keys.into_iter()
        });
        Self {
            after,
            exact,
            token: None,
            done: false,
        }
    }

    fn next(&mut self, r: &Run<'_>, sh: &Shared) -> Option<Listed> {
        let candidates = if let Some(keys) = &mut self.exact {
            if r.stop.load(Ordering::SeqCst) {
                return None;
            }
            let key = keys.next()?;
            let head = sh.timed(r, Stage::List, 0, || {
                unpanicked("the source HEAD", || r.source.head_object(key))
            });
            let candidate = match head {
                Ok(Some(object)) if object.key == key => Candidate {
                    object,
                    head_error: None,
                },
                other => Candidate {
                    object: Object {
                        key: key.into(),
                        size: 0,
                        etag: None,
                        modified: None,
                    },
                    head_error: Some(Error::Source(
                        match other {
                            Ok(None) => HEAD_MISSING,
                            Ok(Some(_)) => HEAD_MISMATCH,
                            Err(_) => HEAD_FAILED,
                        }
                        .into(),
                    )),
                },
            };
            vec![candidate]
        } else {
            if self.done {
                return None;
            }
            let page = retry(|| {
                sh.timed(r, Stage::List, 0, || {
                    r.source.list(self.after, self.token.as_deref())
                })
            });
            let page = match page {
                Ok(page) => page,
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            };
            self.token = page.next;
            self.done = self.token.is_none()
                || page
                    .objects
                    .last()
                    .is_some_and(|o| r.job.past_last_key(&o.key));
            page.objects
                .into_iter()
                .filter(|o| wanted(r, self.after, o))
                .map(|object| Candidate {
                    object,
                    head_error: None,
                })
                .collect()
        };
        Some(Ok(Self::prepare(r, sh, candidates)))
    }

    fn prepare(
        r: &Run<'_>,
        sh: &Shared,
        candidates: Vec<Candidate>,
    ) -> (Vec<Candidate>, HashMap<String, Known>) {
        let objects = || {
            candidates
                .iter()
                .filter(|o| o.head_error.is_none())
                .map(|o| &o.object)
        };
        let known = known_of(r, sh, objects());
        links_of(r, sh, objects(), &known);
        (candidates, known)
    }
}

/// How a candidate reached the coordinator: still being read, skipped without reading, failed
/// before it could be read, or with the result of reading it.
enum ReadState {
    Waiting,
    Skipped(Flag),
    HeadFailed(Error),
    Staged(Result<Staged, Error>),
}

/// Objects in the coordinator's backlog, by sequence number.
type Reading = BTreeMap<u64, (Object, ReadState, Option<Known>)>;

/// The objects holding a worker's resources (docs/plans/ingest-head-of-line.md): sent to be
/// read, read and waiting for their decision (bytes in memory or the spool), or uploading.
/// Objects decided and only waiting to be recorded in order hold none.
#[derive(Default)]
struct Slots {
    active: HashSet<u64>,
    /// The large ones among them.
    large: HashSet<u64>,
    /// The ones over [`SMALL_BYTES`] (the large ones included).
    big: HashSet<u64>,
}

impl Slots {
    /// The object `seq` holds nothing any more.
    fn release(&mut self, seq: u64) {
        self.active.remove(&seq);
        self.large.remove(&seq);
        self.big.remove(&seq);
    }
}

/// The coordinator's side of the existence-check pool.
struct Lookups {
    tx: mpsc::Sender<Vec<String>>,
    /// Threads, and so batches in flight at most.
    threads: usize,
    in_flight: usize,
    /// Hashes in a batch in flight.
    asked: HashSet<String>,
}

/// Where a decided object's upload stands.
enum Upload {
    /// Nothing to write.
    None,
    InFlight,
    Finished(Result<(), Error>),
    /// A zip whose own write waits on its members ([`holds`]): resolved once it is walked and
    /// its members are finished ([`Engine::resolve`]).
    Held(Box<Held>),
}

/// A zip being walked before its own write is decided.
#[derive(Default)]
struct Held {
    /// Its spool file, back from the walk.
    file: Option<Box<dyn SpoolFile>>,
    /// The walk ended without handing it back (it stopped unexpectedly): not complete.
    broken: bool,
}

/// Whether an upload is not settled yet: in flight, or held for its members.
fn unsettled(upload: &Upload) -> bool {
    matches!(upload, Upload::InFlight | Upload::Held(_))
}

/// A top-level object decided in listing order, kept until it and everything before it are
/// finished, so lines are kept in the serial engine's order.
struct Pending {
    seq: u64,
    obj: Object,
    bytes_read: u64,
    outcome: Outcome,
    upload: Upload,
    /// An archive's walk, in walk order (docs/plans/ingest-archives.md).
    unit: Vec<UnitEvent>,
    /// Its walk is not over.
    walking: bool,
    /// The place in `unit` of each walk line, by line number from 1.
    line_at: Vec<usize>,
}

impl Pending {
    /// A pending object with nothing to walk.
    fn plain(seq: u64, obj: Object, bytes_read: u64, outcome: Outcome, upload: Upload) -> Self {
        Self {
            seq,
            obj,
            bytes_read,
            outcome,
            upload,
            unit: Vec::new(),
            walking: false,
            line_at: Vec::new(),
        }
    }

    /// Whether it and everything in its walk is finished, so it can be recorded.
    fn finished(&self) -> bool {
        !unsettled(&self.upload)
            && !self.walking
            && self.unit.iter().all(|e| match e {
                UnitEvent::Line(l) => !unsettled(&l.upload),
                _ => true,
            })
    }
}

/// One step of a listed archive's walk, as the coordinator keeps it until the archive is
/// recorded.
enum UnitEvent {
    Opened,
    Flag { target: usize, flag: Flag },
    Line(Box<MemberLine>),
}

/// A member decided in walk order.
struct MemberLine {
    item: MemberItem,
    outcome: Outcome,
    upload: Upload,
    /// Over one multipart part, for its credit.
    large: bool,
    /// Still holds a walk credit (its upload is in flight).
    credit: bool,
}

/// The coordinator's side of the walk in progress: at most one, since the next archive is
/// decided only after the members of this one.
struct Walk {
    /// The listed archive.
    seq: u64,
    /// None while the archive's own upload decides whether it is opened.
    answers: Option<mpsc::Sender<Opening>>,
    /// Steps received and not yet decided, in walk order.
    queue: VecDeque<WalkEvent>,
    /// The nested zip (its place in the unit) the walk waits on, while its upload decides.
    asking: Option<usize>,
    /// Held zips walked and not yet resolved, innermost last: their place in the unit, none for
    /// the listed archive. Nothing after them is decided until they are, as the serial engine
    /// writes (or not) a zip before going on.
    closing: Vec<Option<usize>>,
}

/// What was decided for a pending object or member.
enum Outcome {
    /// Reading, hashing or the existence check failed.
    Failed(Option<Metrics>, Vec<Flag>, Error),
    /// Not read or not written, with the flags saying why.
    Skipped(Vec<Flag>),
    /// Not read: the index knows it unchanged.
    Unchanged(Known),
    Decided {
        metrics: Metrics,
        verdict: Verdict,
        reason: Reason,
        /// The flags before its type's ([`Fate`]): a failed upload records only these.
        flags: Vec<Flag>,
        r2_key: Option<String>,
        first_time: bool,
        /// What its type adds; none while a zip's upload decides whether it is opened.
        fate: Option<Fate>,
        /// Its depth, for a zip's fate.
        depth: u32,
    },
}

/// The parallel coordinator's state between listing and recording.
struct Flow<'c> {
    reading: Reading,
    pending: VecDeque<Pending>,
    /// Blobs uploading, by SHA-256, with their upload.
    uploading: HashMap<String, PutId>,
    hints: HashMap<String, Answer>,
    tasks: mpsc::Sender<Task>,
    lookups: Lookups,
    slots: Slots,
    walk: Option<Walk>,
    credits: &'c Credits,
}

impl<'r, 'a> Engine<'r, 'a> {
    fn dry(&self) -> bool {
        self.r.job.dry_run
    }

    /// Builds a manifest line.
    #[allow(clippy::too_many_arguments)]
    fn make_line(
        &self,
        item: &Item<'_>,
        m: Option<&Metrics>,
        verdict: Verdict,
        reason: Reason,
        flags: Vec<Flag>,
        hints: Vec<Hint>,
        r2_key: Option<String>,
        error: Option<String>,
    ) -> ManifestLine {
        ManifestLine {
            id: line_id(item.origin, &item.chain),
            origin: item.origin.clone(),
            member: item.member.clone(),
            sha256: m.map(|m| m.sha256.clone()).unwrap_or_default(),
            blake3: m.map(|m| m.blake3.clone()).unwrap_or_default(),
            size: m.map_or(item.declared, |m| m.size),
            mime: m.map_or_else(
                || "application/octet-stream".to_string(),
                |m| m.mime.clone(),
            ),
            kind: m.map_or(Kind::Other, |m| m.kind),
            norm_name: normalise(&item.name).0,
            simhash: m.and_then(|m| m.simhash.clone()),
            verdict,
            reason,
            flags,
            hints,
            r2_key,
            error,
            at_ms: self.r.clock.now_ms(),
            not_opened: None,
            transform: Vec::new(),
            extracted: None,
        }
    }

    /// Gives a listed object's line the transform links its lookup found, and counts them
    /// (docs/plans/transform-links.md).
    fn link_line(&mut self, line: &mut ManifestLine) {
        if self.r.job.transform_links.is_none() {
            return;
        }
        let found = self
            .sh
            .links
            .lock()
            .ok()
            .and_then(|mut links| links.remove(&line.origin.key));
        if let Some(links) = found {
            match strength(&links) {
                Some(Strength::Exact) => self.counters.transform_exact += 1,
                Some(Strength::Ambiguous) => self.counters.transform_ambiguous += 1,
                None => self.counters.transform_none += 1,
            }
            line.transform = links;
        }
        if line.flags.contains(&Flag::Transformed) {
            self.counters.transform_skipped += 1;
            self.counters.transform_skipped_bytes += line.size;
        }
    }

    /// Keeps a line, counting it. Answers its index in the open part.
    fn push_line(&mut self, mut line: ManifestLine, not_opened: bool) -> usize {
        self.count_line(&mut line, not_opened);
        self.count_verdict(&line);
        self.part_bytes += bound_line(&mut line).len() + 1;
        self.lines.push(line);
        self.lines.len() - 1
    }

    /// Keeps the line of an archive whose own fate waits on its members (`keep_archives`
    /// false), counted but for its verdict: [`Engine::settle_held`] counts that once known.
    fn place_held(&mut self, mut line: ManifestLine) -> usize {
        self.count_line(&mut line, false);
        self.lines.push(line);
        self.lines.len() - 1
    }

    /// Gives the held archive line `idx` its verdict, reason, key and error, and counts it.
    fn settle_held(
        &mut self,
        idx: usize,
        verdict: Verdict,
        reason: Reason,
        r2_key: Option<String>,
        error: Option<String>,
    ) {
        let Some(mut line) = self.lines.get(idx).cloned() else {
            return;
        };
        line.verdict = verdict;
        line.reason = reason;
        line.r2_key = r2_key;
        line.error = error;
        self.count_verdict(&line);
        self.part_bytes += bound_line(&mut line).len() + 1;
        self.lines[idx] = line;
    }

    /// Counts a line but for its verdict: files or members, links, flags, lists.
    fn count_line(&mut self, line: &mut ManifestLine, not_opened: bool) {
        if line.member.is_some() {
            self.counters.members += 1;
        } else {
            self.counters.files += 1;
            self.link_line(line);
        }
        for f in &line.flags {
            *self.flags.entry(*f).or_insert(0) += 1;
        }
        if not_opened {
            self.note_not_opened(line);
        }
        if line.not_opened.is_some() {
            self.counters.containers_kept += 1;
        }
    }

    /// Counts a line's verdict: its counters, the report's lists and the duplicate groups.
    fn count_verdict(&mut self, line: &ManifestLine) {
        match line.verdict {
            Verdict::Upload => {
                self.counters.uploaded += 1;
                self.counters.uploaded_bytes += line.size;
            }
            Verdict::WouldUpload => {
                self.counters.would_upload += 1;
                self.counters.would_upload_bytes += line.size;
            }
            Verdict::Duplicate => {
                self.counters.duplicates += 1;
                self.counters.duplicate_bytes += line.size;
            }
            Verdict::Conflict => {
                self.counters.conflicts += 1;
                if self.conflicts.len() < LIST_CAP {
                    self.conflicts.push(line.clone());
                }
            }
            Verdict::Failed => {
                self.counters.failed += 1;
                if self.failures.len() < LIST_CAP {
                    self.failures.push(line.clone());
                }
            }
            Verdict::Unchanged => {
                self.counters.unchanged += 1;
                self.counters.unchanged_bytes += line.size;
            }
            Verdict::Skipped => {
                self.counters.skipped += 1;
                if line.flags.contains(&Flag::TooLarge) && self.too_large.len() < LIST_CAP {
                    self.too_large.push(line.clone());
                }
            }
            Verdict::NotKept => {
                self.counters.archives_not_kept += 1;
                self.counters.archives_not_kept_bytes += line.size;
            }
        }
        if !line.sha256.is_empty()
            && matches!(
                line.verdict,
                Verdict::Upload | Verdict::WouldUpload | Verdict::Duplicate | Verdict::Conflict
            )
        {
            let n = self.dups.len();
            match self.dups.get_mut(&line.sha256) {
                Some(e) => e.0 += 1,
                None if n < DUP_CAP => {
                    self.dups.insert(line.sha256.clone(), (1, line.size));
                }
                None => {}
            }
        }
    }

    /// Counts an archive that was kept but not opened, and lists it.
    fn note_not_opened(&mut self, line: &ManifestLine) {
        self.counters.archives_not_opened += 1;
        if self.not_opened.len() < LIST_CAP {
            self.not_opened.push(line.clone());
        }
    }

    /// Adds a flag to a line of the open part that was kept before the flag was known.
    fn flag_line(&mut self, idx: usize, flag: Flag, not_opened: bool) {
        *self.flags.entry(flag).or_insert(0) += 1;
        let mut copy = None;
        if let Some(l) = self.lines.get_mut(idx) {
            l.flags.push(flag);
            copy = Some(l.clone());
        }
        if not_opened && let Some(l) = copy {
            self.note_not_opened(&l);
        }
    }

    fn error_text(&self, e: &Error) -> String {
        if self.r.job.keys.is_none() {
            return e.to_string();
        }
        // Provider and I/O errors can contain an object path, even in encoded form.
        match e {
            Error::Source(s)
                if matches!(s.as_str(), HEAD_MISSING | HEAD_MISMATCH | HEAD_FAILED) =>
            {
                e.to_string()
            }
            Error::Source(_) => "source: the object could not be read".into(),
            Error::Dest(_) => "destination: the operation failed".into(),
            Error::Io(_) => "local i/o: the operation failed".into(),
            Error::Archive(_) => "the archive could not be read".into(),
            Error::Config(_) | Error::NotBuilt(_) => "the ingest operation is unavailable".into(),
            Error::Exists | Error::Exhausted => e.to_string(),
        }
    }

    /// Keeps a `Failed` line: never a duplicate.
    fn fail(&mut self, item: &Item<'_>, m: Option<&Metrics>, flags: Vec<Flag>, e: Error) -> usize {
        let msg = self.error_text(&e);
        self.last_error = Some(msg.clone());
        // No object name: keys can be personal (docs/plans/ingest-stall.md).
        self.sh.watch.log(&format!(
            "a file of {} bytes failed: {msg}",
            m.map_or(item.declared, |m| m.size)
        ));
        let line = self.make_line(
            item,
            m,
            Verdict::Failed,
            Reason::Error,
            flags,
            Vec::new(),
            None,
            Some(msg),
        );
        self.push_line(line, false)
    }

    /// Keeps a `Skipped` line: the bytes were not read.
    fn skip(&mut self, item: &Item<'_>, flags: Vec<Flag>) -> usize {
        let line = self.make_line(
            item,
            None,
            Verdict::Skipped,
            Reason::Flagged,
            flags,
            Vec::new(),
            None,
            None,
        );
        self.push_line(line, false)
    }

    /// In-run hints for a first sighting of `sha`.
    fn hints_for(&mut self, item: &Item<'_>, m: &Metrics) -> Vec<Hint> {
        let mut hints = Vec::new();
        let key = (normalise(&item.name).0, m.size);
        match self.names.get(&key) {
            Some(other) if *other != m.sha256 => hints.push(Hint {
                kind: "same_name_size".into(),
                other: other.clone(),
                score: None,
            }),
            Some(_) => {}
            None => {
                if self.names.len() < HINT_CAP {
                    self.names.insert(key, m.sha256.clone());
                }
            }
        }
        let sim = m
            .simhash
            .as_deref()
            .and_then(|h| u64::from_str_radix(h, 16).ok());
        if let Some(sim) = sim {
            for (s, other) in &self.sims {
                let bits = hamming(*s, sim);
                if *other != m.sha256 && bits <= NEAR_BITS {
                    hints.push(Hint {
                        kind: "near_text".into(),
                        other: other.clone(),
                        score: Some(f64::from(bits)),
                    });
                    break;
                }
            }
            if self.sims.len() < SIM_CAP {
                self.sims.push((sim, m.sha256.clone()));
            }
        }
        hints
    }

    /// Looks up, decides, writes and records one file or member, then opens it when it is a
    /// zip that is not left behind. Failures become `Failed` lines.
    fn finish_file(&mut self, item: &Item<'_>, staged: Staged, budget: Option<&mut Budget>) {
        let r = self.r;
        let dry = self.dry();
        let mut staged = staged;
        let metrics = staged.metrics.clone();
        let sha = metrics.sha256.clone();
        let first_time = !self.seen.contains(&sha);
        let mut flags = item.flags.clone();
        if staged.over_spool {
            flags.push(Flag::OverSpool);
        }
        if self.dropped.contains(&sha) {
            // An archive this run opened completely and did not keep: its members are stored.
            let line = self.make_line(
                item,
                Some(&metrics),
                Verdict::NotKept,
                Reason::SeenInRun,
                flags,
                Vec::new(),
                None,
                None,
            );
            self.push_line(line, false);
            return;
        }
        let lookup = if first_time {
            let key = blob_key(&sha);
            match retry(|| self.sh.timed(r, Stage::Lookup, 0, || r.dest.head(&key))) {
                Ok(None) => Lookup::Absent,
                Ok(Some(h)) => Lookup::Present(h),
                Err(e) => {
                    self.fail(item, Some(&metrics), flags, e);
                    return;
                }
            }
        } else {
            Lookup::SeenInRun
        };
        let d = decide(&metrics, &lookup, dry);
        let r2_key = match d.verdict {
            Verdict::Upload | Verdict::WouldUpload | Verdict::Duplicate => Some(blob_key(&sha)),
            Verdict::Conflict => Some(quarantine_key(&r.job.run, &sha)),
            _ => None,
        };
        let writes = !dry && matches!(d.verdict, Verdict::Upload | Verdict::Conflict);
        if writes && too_large(r, metrics.size) {
            flags.push(Flag::TooLarge);
            self.skip(item, flags);
            return;
        }
        let again = item.depth == 0 && self.sh.reopens(&item.origin.key);
        if holds(r, &staged, d.verdict, item.depth, again) {
            let hints = if first_time {
                self.hints_for(item, &metrics)
            } else {
                Vec::new()
            };
            let line = self.make_line(
                item,
                Some(&metrics),
                d.verdict,
                d.reason,
                flags,
                hints,
                r2_key,
                None,
            );
            self.finish_held(item, staged, line, budget);
            return;
        }
        let mut d = d;
        if writes && let Some(key) = &r2_key {
            match put(r, self.sh, key, &mut staged.file, &metrics, item.reopen) {
                Ok(()) => {}
                // A listed object is left for a continuation; a member fails.
                Err(Error::Exhausted) if item.depth == 0 => {
                    self.exhausted = true;
                    return;
                }
                // The create-only write found the blob: R2 holds these bytes.
                Err(Error::Exists) => {
                    if d.verdict == Verdict::Upload {
                        d.verdict = Verdict::Duplicate;
                        d.reason = Reason::InR2;
                    }
                }
                Err(e) => {
                    self.fail(item, Some(&metrics), flags, e);
                    return;
                }
            }
        }
        // A conflicting file is not remembered: its blob key does not hold these bytes.
        if d.verdict != Verdict::Conflict {
            self.seen.insert(sha.clone());
        }
        let hints = if first_time {
            self.hints_for(item, &metrics)
        } else {
            Vec::new()
        };

        let redo = self.redoes(&item.origin.key);
        let fate = fate(&staged, d.verdict, item.depth, r.job.limits.max_depth, redo);
        flags.extend(fate.flags);
        let mut line = self.make_line(
            item,
            Some(&metrics),
            d.verdict,
            d.reason,
            flags,
            hints,
            r2_key,
            None,
        );
        line.not_opened = fate.note;
        let idx = self.push_line(line, fate.not_opened);
        if fate.open
            && let Some(f) = staged.file
        {
            self.open_zip(f, item, &sha, idx, budget);
        }
    }

    /// A zip to open in a run that does not keep archives ([`holds`]), decided `line` (an
    /// upload or would-be upload): opened first, from its spool file, and only then written,
    /// unless every member ended stored or already held ([`complete`]), when it is recorded
    /// `not_kept` instead. Nothing is lost: a container is left unwritten only when each of its
    /// members is (an archive kept whole counting as stored).
    fn finish_held(
        &mut self,
        item: &Item<'_>,
        mut staged: Staged,
        line: ManifestLine,
        budget: Option<&mut Budget>,
    ) {
        let r = self.r;
        let metrics = staged.metrics.clone();
        let sha = metrics.sha256.clone();
        let (verdict, reason, key) = (line.verdict, line.reason, line.r2_key.clone());
        // A listed archive's lines are taken back if the write budget runs out before its own
        // write: the continuation records it again whole.
        let before = (item.depth == 0).then(|| self.snapshot());
        let idx = self.place_held(line);
        let mut file = staged.file.take();
        if let Some(f) = file.take() {
            file = Some(self.open_zip(f, item, &sha, idx, budget));
        }
        // Held though R2 holds it: a zip kept whole by an earlier run, opened again.
        let reopened = verdict == Verdict::Duplicate;
        if let Some(proof) = complete(&self.lines[idx..], item.chain.len(), reopened) {
            self.dropped.insert(sha);
            self.lines[idx].extracted = Some(proof);
            self.settle_held(idx, Verdict::NotKept, Reason::Extracted, None, None);
            return;
        }
        if reopened || self.dry() {
            // Still not opened completely: R2 already holds it whole (or a dry run writes
            // nothing).
            self.seen.insert(sha);
            self.settle_held(idx, verdict, reason, key, None);
            return;
        }
        let Some(k) = key.clone() else {
            self.settle_held(idx, verdict, reason, key, None);
            return;
        };
        match put(r, self.sh, &k, &mut file, &metrics, item.reopen) {
            Ok(()) => {
                self.seen.insert(sha);
                self.settle_held(idx, verdict, reason, key, None);
            }
            Err(Error::Exists) => {
                self.seen.insert(sha);
                self.settle_held(idx, Verdict::Duplicate, Reason::InR2, key, None);
            }
            Err(Error::Exhausted) if item.depth == 0 => {
                if let Some(before) = before {
                    self.restore(before);
                }
                self.exhausted = true;
            }
            Err(e) => {
                let msg = self.error_text(&e);
                self.last_error = Some(msg.clone());
                self.sh
                    .watch
                    .log(&format!("a file of {} bytes failed: {msg}", metrics.size));
                self.settle_held(idx, Verdict::Failed, Reason::Error, None, Some(msg));
            }
        }
    }

    /// What a listed object's recording changes, to take back ([`Engine::restore`]).
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            lines: self.lines.len(),
            part_bytes: self.part_bytes,
            flags: self.flags.clone(),
            lists: [
                self.conflicts.len(),
                self.failures.len(),
                self.not_opened.len(),
                self.too_large.len(),
            ],
        }
    }

    /// Takes back the lines and report entries kept since `s`.
    fn restore(&mut self, s: Snapshot) {
        self.lines.truncate(s.lines);
        self.part_bytes = s.part_bytes;
        self.flags = s.flags;
        self.conflicts.truncate(s.lists[0]);
        self.failures.truncate(s.lists[1]);
        self.not_opened.truncate(s.lists[2]);
        self.too_large.truncate(s.lists[3]);
    }

    /// Goes through a zip's members, each as a file of its own. Answers the file back.
    fn open_zip(
        &mut self,
        mut file: Box<dyn SpoolFile>,
        item: &Item<'_>,
        parent_sha: &str,
        idx: usize,
        budget: Option<&mut Budget>,
    ) -> Box<dyn SpoolFile> {
        self.walk_zip(file.as_mut(), item, parent_sha, idx, budget);
        file
    }

    /// [`Engine::open_zip`] over the borrowed file.
    fn walk_zip(
        &mut self,
        file: &mut dyn SpoolFile,
        item: &Item<'_>,
        parent_sha: &str,
        idx: usize,
        budget: Option<&mut Budget>,
    ) {
        let r = self.r;
        let size = spooled_size(file);
        let mut own;
        let budget = match budget {
            Some(b) => b,
            None => {
                own = archive_budget(r, size);
                &mut own
            }
        };
        let mut zip = match Zip::open(file) {
            Ok(z) => z,
            Err(_) => {
                self.flag_line(idx, Flag::Unreadable, true);
                return;
            }
        };
        if over_scratch(r, size, &zip) {
            // Kept whole, not opened: the run goes on.
            self.flag_line(idx, Flag::OverScratch, true);
            return;
        }
        self.counters.archives_opened += 1;
        if !r.job.keep_archives && zip.hides_entries() {
            self.flag_line(idx, Flag::DuplicateNames, false);
        }
        for entry in zip.entries() {
            if entry.is_dir {
                continue;
            }
            let mut chain = item.chain.clone();
            chain.push(entry.index);
            let child = Item {
                origin: item.origin,
                name: entry.path.clone(),
                member: Some(Member {
                    parent_sha256: parent_sha.to_string(),
                    path: entry.path.clone(),
                    raw_name: entry.raw_name.clone(),
                    index: entry.index,
                    depth: item.depth + 1,
                    chain: chain.clone(),
                }),
                chain,
                flags: entry
                    .flags
                    .iter()
                    .copied()
                    .filter(|f| *f == Flag::UnsafePath)
                    .collect(),
                depth: item.depth + 1,
                declared: entry.declared_size,
                reopen: None,
            };
            if entry
                .flags
                .iter()
                .any(|f| matches!(f, Flag::Encrypted | Flag::Symlink))
            {
                self.skip(&child, entry.flags.clone());
                continue;
            }
            let (mut out, ticket) = match self.sh.member_file(r, entry.declared_size, None) {
                Ok(got) => got,
                Err(e) => {
                    self.fail(&child, None, child.flags.clone(), e);
                    continue;
                }
            };
            let extracting = &mut Extracting {
                inner: out.as_mut(),
                watch: &self.sh.watch,
                clock: r.clock,
            };
            match zip.extract(entry.index, budget, extracting) {
                Ok(Ok(_)) => {}
                Ok(Err(flag @ (Flag::BombSuspect | Flag::TooManyEntries))) => {
                    self.flag_line(idx, flag, true);
                    break;
                }
                Ok(Err(flag)) => {
                    let mut flags = child.flags.clone();
                    flags.push(flag);
                    self.skip(&child, flags);
                    continue;
                }
                Err(e) => {
                    self.fail(&child, None, child.flags.clone(), e);
                    continue;
                }
            }
            match retry(|| hash_file(r, self.sh, out.as_mut())) {
                Ok(mut metrics) => {
                    let mut file = Some(out);
                    let (zip, container) = refine(&mut metrics, &mut file, &entry.path);
                    let staged = Staged {
                        metrics,
                        file,
                        over_spool: false,
                        zip,
                        container,
                        ticket: Some(ticket),
                    };
                    self.finish_file(&child, staged, Some(&mut *budget));
                }
                Err(e) => {
                    self.fail(&child, None, child.flags.clone(), e);
                }
            }
        }
    }

    /// Where a listed object came from.
    fn origin_of(&self, obj: &Object) -> Origin {
        let (account, bucket) = match &self.r.job.source {
            SourceSpec::S3 {
                account, bucket, ..
            } => (account.clone(), bucket.clone()),
            SourceSpec::Local { account, root } => (account.clone(), root.clone()),
        };
        Origin {
            account,
            bucket,
            key: obj.key.clone(),
            etag: obj.etag.clone(),
            listed_size: obj.size,
            modified: obj.modified.clone(),
            mail: None,
        }
    }

    /// Handles one listed object.
    fn object(&mut self, obj: &Object) {
        let r = self.r;
        if too_large(r, obj.size) {
            self.object_skipped(obj, Flag::TooLarge);
            return;
        }
        if self.sh.transformed(r, &obj.key) {
            self.object_skipped(obj, Flag::Transformed);
            return;
        }
        let staged = retry(|| stage(r, self.sh, &obj.key, obj.size, None, true));
        self.object_staged(obj, staged);
    }

    /// Records a listed object this run does not read (too large, or transformed), with `flag`.
    fn object_skipped(&mut self, obj: &Object, flag: Flag) {
        let origin = self.origin_of(obj);
        let item = top_item(&origin, obj);
        self.counters.listed += 1;
        self.counters.listed_bytes += obj.size;
        self.skip(&item, vec![flag]);
        self.after_key = Some(obj.key.clone());
    }

    /// Records the line of an unchanged object (not read): its blob is stored, so a later
    /// sighting of the same bytes in this run is a duplicate. The caller counts it as listed.
    fn unchanged_line(&mut self, item: &Item<'_>, k: &Known) -> usize {
        let m = known_metrics(k);
        let line = self.make_line(
            item,
            Some(&m),
            Verdict::Unchanged,
            Reason::SameSource,
            Vec::new(),
            Vec::new(),
            Some(blob_key(&k.sha256)),
            None,
        );
        self.push_line(line, false)
    }

    /// Records a listed object the index knows unchanged, without reading it.
    fn object_unchanged(&mut self, obj: &Object, k: &Known) {
        let origin = self.origin_of(obj);
        let item = top_item(&origin, obj);
        self.counters.listed += 1;
        self.counters.listed_bytes += obj.size;
        self.unchanged_line(&item, k);
        self.seen.insert(k.sha256.clone());
        self.after_key = Some(obj.key.clone());
    }

    /// Records one listed object whose bytes were read (or failed to be read): looks it up,
    /// decides, writes and opens it.
    fn object_staged(&mut self, obj: &Object, staged: Result<Staged, Error>) {
        let origin = self.origin_of(obj);
        let item = top_item(&origin, obj);
        let before = self.counters.clone();
        self.counters.listed += 1;
        self.counters.listed_bytes += obj.size;
        match staged {
            Ok(staged) => {
                self.counters.bytes_read += staged.metrics.size;
                self.finish_file(&item, staged, None);
            }
            Err(e) => {
                self.fail(&item, None, Vec::new(), e);
            }
        }
        if self.exhausted {
            // Not recorded: the continuation starts at this object.
            self.counters = before;
            return;
        }
        self.after_key = Some(obj.key.clone());
    }

    /// After each finished top-level object: a checkpoint when the open part is full, else a
    /// status now and then.
    fn after_object(&mut self) -> Result<(), Error> {
        self.sh.watch.moved(self.r.clock.now_ms());
        if self.lines.len() >= PART_LINES || self.part_bytes >= PART_BYTES {
            self.checkpoint()?;
            self.status(RunState::Running);
        } else if self.r.clock.now_ms() - self.last_status_ms >= STATUS_EVERY_MS {
            self.status(RunState::Running);
        }
        self.settle();
        Ok(())
    }

    /// Notes that every line kept so far belongs to a fully recorded listed object.
    fn settle(&mut self) {
        self.settled = self.mark();
        self.settled_lines = self.lines.len();
    }

    /// The state now, between listed objects: a redo not yet recorded is still to do.
    fn mark(&self) -> Mark {
        Mark {
            after_key: self.after_key.clone(),
            counters: self.counters.clone(),
            inside: self
                .redo
                .clone()
                .filter(|k| self.after_key.as_deref() < Some(k.as_str())),
        }
    }

    /// Whether this run needs no existence check for `sha`: it stored or confirmed the blob, or
    /// opened such an archive completely and did not keep it.
    fn known(&self, sha: &str) -> bool {
        self.seen.contains(sha) || self.dropped.contains(sha)
    }

    /// Whether listed object `key` is the one this run records again ([`Engine::redo`]), or a
    /// zip kept whole that it opens again ([`Shared::reopens`]): its held zips are opened.
    fn redoes(&self, key: &str) -> bool {
        self.redo.as_deref() == Some(key) || self.sh.reopens(key)
    }

    /// Decides a staged file or member in order, with the rules and state of
    /// [`Engine::finish_file`]: looks it up (an answer from the pool, else one HEAD), decides,
    /// and hands a write to the pool as upload `id`. `base` is its flags before any the
    /// decision adds. A zip to open keeps its file: answered here when nothing is written, else
    /// sent back with the upload's result, which also decides its [`Fate`]. `redo`: it is (or is
    /// in) the listed object this run records again ([`Engine::redo`]).
    #[allow(clippy::too_many_arguments)]
    fn decide_staged(
        &mut self,
        flow: &mut Flow<'_>,
        id: PutId,
        mut staged: Staged,
        base: Vec<Flag>,
        depth: u32,
        reopen: Option<String>,
        redo: bool,
    ) -> (Outcome, Upload, Option<Box<dyn SpoolFile>>) {
        let r = self.r;
        let metrics = staged.metrics.clone();
        let sha = metrics.sha256.clone();
        let first_time = !self.seen.contains(&sha);
        let mut flags = base;
        if staged.over_spool {
            flags.push(Flag::OverSpool);
        }
        // Its spool reservation: pinned while its file waits on a walk (kept to be opened, or
        // held for its members), else releasing (docs/plans/ingest-stall.md, spool admission).
        // Given back when its file drops.
        let ticket = staged.ticket.take();
        let pin = |on: bool| {
            if let Some(t) = &ticket {
                t.pin(on);
            }
        };
        // An answer for a hash already seen in this run is not needed any more.
        let answer = flow.hints.remove(&sha);
        if self.dropped.contains(&sha) {
            // An archive this run opened completely and did not keep: its members are stored.
            let outcome = Outcome::Decided {
                metrics,
                verdict: Verdict::NotKept,
                reason: Reason::SeenInRun,
                flags,
                r2_key: None,
                first_time: false,
                fate: Some(Fate::default()),
                depth,
            };
            return (outcome, Upload::None, None);
        }
        let lookup = if first_time {
            let head = match answer {
                Some(answer) => answer,
                None => {
                    let key = blob_key(&sha);
                    retry(|| self.sh.timed(r, Stage::Lookup, 0, || r.dest.head(&key)))
                }
            };
            match head {
                Ok(None) => Lookup::Absent,
                Ok(Some(h)) => Lookup::Present(h),
                Err(e) => return (Outcome::Failed(Some(metrics), flags, e), Upload::None, None),
            }
        } else {
            Lookup::SeenInRun
        };
        let d = decide(&metrics, &lookup, self.dry());
        let r2_key = match d.verdict {
            Verdict::Upload | Verdict::WouldUpload | Verdict::Duplicate => Some(blob_key(&sha)),
            Verdict::Conflict => Some(quarantine_key(&r.job.run, &sha)),
            _ => None,
        };
        let writes = !self.dry() && matches!(d.verdict, Verdict::Upload | Verdict::Conflict);
        if writes && too_large(r, metrics.size) {
            flags.push(Flag::TooLarge);
            return (Outcome::Skipped(flags), Upload::None, None);
        }
        // A listed zip kept whole by an earlier run, opened again (`reopen` names a listed
        // object's key).
        let again = depth == 0 && reopen.as_deref().is_some_and(|k| self.sh.reopens(k));
        if holds(r, &staged, d.verdict, depth, again) {
            // Walked first; its own write is decided once its members are ([`Engine::resolve`]).
            pin(true);
            let kept = staged.file.take();
            let outcome = Outcome::Decided {
                metrics,
                verdict: d.verdict,
                reason: d.reason,
                flags,
                r2_key,
                first_time,
                fate: Some(Fate {
                    open: true,
                    ..Fate::default()
                }),
                depth,
            };
            return (outcome, Upload::Held(Box::default()), kept);
        }
        // Remembered now, so a later sighting is a duplicate; forgotten again if the upload
        // fails (a later sighting of an uploading blob waits for its result).
        let conflict = d.verdict == Verdict::Conflict;
        if !conflict {
            self.seen.insert(sha.clone());
        }
        let max_depth = r.job.limits.max_depth;
        let mut kept = None;
        let (upload, fate) = match (&r2_key, writes) {
            (Some(key), true) => {
                // A zip's fate waits for its upload: a create-only write that finds the blob
                // makes it a duplicate, which is not opened.
                let deferred = staged.zip;
                pin(deferred);
                let task = Task::Put {
                    id,
                    key: key.clone(),
                    file: staged.file.take(),
                    metrics: metrics.clone(),
                    reopen,
                    keep: deferred,
                };
                if flow.tasks.send(task).is_ok() {
                    if !conflict {
                        flow.uploading.insert(sha.clone(), id);
                    }
                    let fate =
                        (!deferred).then(|| fate(&staged, d.verdict, depth, max_depth, redo));
                    (Upload::InFlight, fate)
                } else {
                    if !conflict {
                        self.seen.remove(&sha);
                    }
                    let ended = Err(Error::Io("the worker pool ended".into()));
                    (Upload::Finished(ended), Some(Fate::default()))
                }
            }
            _ => {
                let fate = fate(&staged, d.verdict, depth, max_depth, redo);
                if fate.open {
                    kept = staged.file.take();
                }
                pin(fate.open);
                (Upload::None, Some(fate))
            }
        };
        let outcome = Outcome::Decided {
            metrics,
            verdict: d.verdict,
            reason: d.reason,
            flags,
            r2_key,
            first_time,
            fate,
            depth,
        };
        (outcome, upload, kept)
    }

    /// Hands the walk of listed archive `seq` (SHA-256 `parent_sha`, in `file`) to the pool.
    fn start_walk(
        &mut self,
        flow: &mut Flow<'_>,
        seq: u64,
        file: Box<dyn SpoolFile>,
        parent_sha: String,
    ) -> Result<(), Error> {
        let (tx, rx) = mpsc::channel();
        flow.tasks
            .send(Task::Walk {
                seq,
                file,
                parent_sha,
                answers: rx,
            })
            .map_err(|_| Error::Io("the worker pool ended".into()))?;
        if let Ok(at) = flow.pending.binary_search_by_key(&seq, |p| p.seq) {
            flow.pending[at].walking = true;
        }
        flow.walk = Some(Walk {
            seq,
            answers: Some(tx),
            queue: VecDeque::new(),
            asking: None,
            closing: Vec::new(),
        });
        Ok(())
    }

    /// Records an upload's result on its pending object or member. A zip waiting on it learns
    /// its fate: a listed archive's walk starts, or a walk waiting on a nested zip hears
    /// whether to open it.
    fn put_done(
        &mut self,
        flow: &mut Flow<'_>,
        id: PutId,
        result: Result<(), Error>,
        file: Option<Box<dyn SpoolFile>>,
    ) -> Result<(), Error> {
        let seq = id.seq();
        if let PutId::Top(_) = id {
            flow.slots.release(seq);
        }
        // Pending objects are in sequence order.
        let Ok(at) = flow.pending.binary_search_by_key(&seq, |p| p.seq) else {
            return Ok(());
        };
        let max_depth = self.r.job.limits.max_depth;
        let redo = self.redoes(&flow.pending[at].obj.key);
        let p = &mut flow.pending[at];
        let (outcome, upload) = match id {
            PutId::Top(_) => (&mut p.outcome, &mut p.upload),
            PutId::Member(_, i) => match p.unit.get_mut(i) {
                Some(UnitEvent::Line(l)) => {
                    if l.credit {
                        l.credit = false;
                        flow.credits.release(l.large);
                    }
                    (&mut l.outcome, &mut l.upload)
                }
                _ => return Ok(()),
            },
        };
        let Outcome::Decided {
            metrics,
            verdict,
            reason,
            fate,
            depth,
            ..
        } = outcome
        else {
            return Ok(());
        };
        let result = match result {
            // The create-only write found the blob: R2 holds these bytes.
            Err(Error::Exists) => {
                if *verdict == Verdict::Upload {
                    *verdict = Verdict::Duplicate;
                    *reason = Reason::InR2;
                }
                Ok(())
            }
            other => other,
        };
        if *verdict != Verdict::Conflict {
            if flow.uploading.get(&metrics.sha256) == Some(&id) {
                flow.uploading.remove(&metrics.sha256);
            }
            if result.is_err() {
                self.seen.remove(&metrics.sha256);
            }
        }
        let mut open = None;
        if fate.is_none() {
            let decided = if result.is_ok() {
                zip_fate(*verdict, *depth, max_depth, redo)
            } else {
                Fate::default()
            };
            if decided.open {
                open = file;
            }
            *fate = Some(decided);
        }
        let sha = metrics.sha256.clone();
        *upload = Upload::Finished(result);
        match id {
            PutId::Top(seq) => {
                if flow
                    .walk
                    .as_ref()
                    .is_some_and(|w| w.seq == seq && w.answers.is_none())
                {
                    match open {
                        Some(file) => self.start_walk(flow, seq, file, sha)?,
                        None => flow.walk = None,
                    }
                }
            }
            PutId::Member(seq, i) => {
                if let Some(w) = flow.walk.as_mut()
                    && w.seq == seq
                    && w.asking == Some(i)
                {
                    w.asking = None;
                    if let Some(tx) = &w.answers {
                        let _ = tx.send(open);
                    }
                }
            }
        }
        Ok(())
    }

    /// Keeps the line of a decided object or member as the serial engine would. Answers its
    /// index in the open part.
    fn record(&mut self, item: &Item<'_>, outcome: Outcome, upload: Upload) -> usize {
        match outcome {
            Outcome::Failed(m, flags, e) => self.fail(item, m.as_ref(), flags, e),
            Outcome::Skipped(flags) => self.skip(item, flags),
            Outcome::Unchanged(k) => self.unchanged_line(item, &k),
            Outcome::Decided {
                metrics,
                verdict,
                reason,
                mut flags,
                r2_key,
                first_time,
                fate,
                ..
            } => match upload {
                Upload::Finished(Err(e)) => self.fail(item, Some(&metrics), flags, e),
                _ => {
                    let fate = fate.unwrap_or_default();
                    flags.extend(fate.flags);
                    let hints = if first_time {
                        self.hints_for(item, &metrics)
                    } else {
                        Vec::new()
                    };
                    let mut line = self.make_line(
                        item,
                        Some(&metrics),
                        verdict,
                        reason,
                        flags,
                        hints,
                        r2_key,
                        None,
                    );
                    line.not_opened = fate.note;
                    line.extracted = fate.extracted;
                    self.push_line(line, fate.not_opened)
                }
            },
        }
    }

    /// Keeps the lines of every finished object at the front of `pending`, in order: an
    /// archive's own line, then its walk's, in walk order.
    fn drain(&mut self, pending: &mut VecDeque<Pending>) -> Result<(), Error> {
        while pending.front().is_some_and(Pending::finished) {
            if pending
                .front()
                .is_some_and(|p| matches!(p.upload, Upload::Finished(Err(Error::Exhausted))))
            {
                // Stop before it: nothing from here on is recorded, so a continuation starts
                // at this object.
                self.exhausted = true;
                pending.clear();
                return Ok(());
            }
            let Some(p) = pending.pop_front() else { break };
            let origin = self.origin_of(&p.obj);
            let item = top_item(&origin, &p.obj);
            self.counters.listed += 1;
            self.counters.listed_bytes += p.obj.size;
            self.counters.bytes_read += p.bytes_read;
            let top = self.record(&item, p.outcome, p.upload);
            // Line indexes by walk line number, the archive's own first.
            let mut targets = vec![top];
            for step in p.unit {
                match step {
                    UnitEvent::Opened => self.counters.archives_opened += 1,
                    UnitEvent::Flag { target, flag } => {
                        if let Some(&idx) = targets.get(target) {
                            self.flag_line(idx, flag, flag != Flag::DuplicateNames);
                        }
                    }
                    UnitEvent::Line(l) => {
                        let l = *l;
                        let member = l.item.item(&origin);
                        targets.push(self.record(&member, l.outcome, l.upload));
                    }
                }
            }
            self.after_key = Some(p.obj.key.clone());
            self.after_object()?;
        }
        Ok(())
    }

    /// Sends the first-seen hashes among the members and objects read so far to the
    /// existence-check pool, in batches of up to [`HEAD_BATCH`], while it has room: the walk's
    /// members first, since they are next in order. The coordinator never waits on a check: an
    /// object whose answer is still out waits in order, as one whose hash is uploading does
    /// (docs/plans/ingest-bytes.md).
    fn request_lookups(&self, flow: &mut Flow<'_>) {
        if flow.hints.len() > 4 * HEAD_BATCH {
            // Unused answers (hashes decided another way) are dropped; the ones an object or
            // member read and not yet decided waits for are kept. Dropping those too let a full
            // backlog's answers be thrown away as fast as they came, so the oldest object never
            // had its answer when its turn came.
            let awaited: HashSet<&String> = flow
                .walk
                .iter()
                .flat_map(|w| w.queue.iter())
                .filter_map(|e| match e {
                    WalkEvent::Staged { staged, .. } => Some(&staged.metrics.sha256),
                    _ => None,
                })
                .chain(flow.reading.values().filter_map(|(_, s, _)| match s {
                    ReadState::Staged(Ok(staged)) => Some(&staged.metrics.sha256),
                    _ => None,
                }))
                .collect();
            let awaited: HashSet<String> = awaited.into_iter().cloned().collect();
            flow.hints.retain(|sha, _| awaited.contains(sha));
        }
        while flow.lookups.in_flight < flow.lookups.threads {
            let mut want: Vec<String> = Vec::new();
            let mut batch = HashSet::new();
            let members = flow
                .walk
                .iter()
                .flat_map(|w| w.queue.iter())
                .filter_map(|e| match e {
                    WalkEvent::Staged { staged, .. } => Some(&staged.metrics.sha256),
                    _ => None,
                });
            let listed = flow.reading.values().filter_map(|(_, s, _)| match s {
                ReadState::Staged(Ok(staged)) => Some(&staged.metrics.sha256),
                _ => None,
            });
            for sha in members.chain(listed) {
                if !self.known(sha)
                    && !flow.hints.contains_key(sha)
                    && !flow.uploading.contains_key(sha)
                    && !flow.lookups.asked.contains(sha)
                    && batch.insert(sha.clone())
                {
                    want.push(sha.clone());
                    if want.len() >= HEAD_BATCH {
                        break;
                    }
                }
            }
            if want.is_empty() {
                return;
            }
            flow.lookups.asked.extend(want.iter().cloned());
            if flow.lookups.tx.send(want).is_err() {
                return;
            }
            flow.lookups.in_flight += 1;
        }
    }

    /// Decides the steps of the walk in progress, in walk order, as far as their existence
    /// answers and the uploads of the same blobs allow.
    fn decide_walk(&mut self, flow: &mut Flow<'_>) -> Result<(), Error> {
        loop {
            let Some(w) = flow.walk.as_mut() else {
                return Ok(());
            };
            if w.answers.is_none() || w.asking.is_some() {
                return Ok(());
            }
            if !w.closing.is_empty() {
                if self.resolve(flow)? {
                    continue;
                }
                return Ok(());
            }
            let Some(front) = w.queue.front() else {
                return Ok(());
            };
            if let WalkEvent::Staged { staged, .. } = front {
                let sha = &staged.metrics.sha256;
                // The same blob is uploading, or a first sighting has no answer yet.
                if flow.uploading.contains_key(sha)
                    || (!self.known(sha) && !flow.hints.contains_key(sha))
                {
                    return Ok(());
                }
            }
            let Some(event) = w.queue.pop_front() else {
                return Ok(());
            };
            let seq = w.seq;
            let at = flow
                .pending
                .binary_search_by_key(&seq, |p| p.seq)
                .map_err(|_| Error::Io("an archive's walk lost its object".into()))?;
            let i = flow.pending[at].unit.len();
            let event = match event {
                WalkEvent::Closed { target, file } => {
                    // A held zip is resolved before anything after it is decided.
                    let p = &mut flow.pending[at];
                    let spot = match target {
                        0 => None,
                        n => p.line_at.get(n - 1).copied(),
                    };
                    let upload = match spot {
                        None if target == 0 => Some(&mut p.upload),
                        None => None,
                        Some(u) => match p.unit.get_mut(u) {
                            Some(UnitEvent::Line(l)) => Some(&mut l.upload),
                            _ => None,
                        },
                    };
                    if let Some(Upload::Held(h)) = upload {
                        h.file = Some(file);
                        if let Some(w) = flow.walk.as_mut() {
                            w.closing.push(spot);
                        }
                    }
                    continue;
                }
                WalkEvent::End => {
                    // Held zips the walk did not hand back (it stopped unexpectedly): not
                    // complete, so kept whole (a listed one from its source), outermost first.
                    let p = &mut flow.pending[at];
                    let mut open: Vec<Option<usize>> = Vec::new();
                    if let Upload::Held(h) = &mut p.upload {
                        h.broken = true;
                        open.push(None);
                    }
                    for (u, e) in p.unit.iter_mut().enumerate() {
                        if let UnitEvent::Line(l) = e
                            && let Upload::Held(h) = &mut l.upload
                        {
                            h.broken = true;
                            open.push(Some(u));
                        }
                    }
                    if !open.is_empty()
                        && let Some(w) = flow.walk.as_mut()
                    {
                        w.closing = open;
                        w.queue.push_front(WalkEvent::End);
                        continue;
                    }
                    WalkEvent::End
                }
                other => other,
            };
            let line = |item, outcome| {
                UnitEvent::Line(Box::new(MemberLine {
                    item,
                    outcome,
                    upload: Upload::None,
                    large: false,
                    credit: false,
                }))
            };
            let step = match event {
                WalkEvent::Opened => UnitEvent::Opened,
                WalkEvent::Flag { target, flag } => UnitEvent::Flag { target, flag },
                WalkEvent::Skip { item, flags } => line(item, Outcome::Skipped(flags)),
                WalkEvent::Fail { item, flags, error } => {
                    line(item, Outcome::Failed(None, flags, error))
                }
                WalkEvent::Staged {
                    item,
                    staged,
                    large,
                    asks,
                } => {
                    let base = item.flags.clone();
                    let id = PutId::Member(seq, i);
                    let redo = self.redoes(&flow.pending[at].obj.key);
                    let (outcome, upload, kept) =
                        self.decide_staged(flow, id, staged, base, item.depth, None, redo);
                    let in_flight = matches!(upload, Upload::InFlight);
                    if !in_flight {
                        flow.credits.release(large);
                    }
                    if asks && let Some(w) = flow.walk.as_mut() {
                        if matches!(outcome, Outcome::Decided { fate: None, .. }) {
                            w.asking = Some(i);
                        } else if let Some(tx) = &w.answers {
                            let _ = tx.send(kept);
                        }
                    }
                    UnitEvent::Line(Box::new(MemberLine {
                        item,
                        outcome,
                        upload,
                        large,
                        credit: in_flight,
                    }))
                }
                WalkEvent::End => {
                    flow.pending[at].walking = false;
                    flow.walk = None;
                    return Ok(());
                }
                // Handled above.
                WalkEvent::Closed { .. } => return Ok(()),
            };
            let p = &mut flow.pending[at];
            if matches!(step, UnitEvent::Line(_)) {
                p.line_at.push(i);
            }
            p.unit.push(step);
        }
    }

    /// Resolves the innermost held zip of the walk in progress ([`Walk::closing`]) once every
    /// line after it is settled: not kept when it was opened completely and every member of it
    /// is held ([`held_verdict`]), else written whole from its spool file (a listed one, if its
    /// file is gone, from a verified re-read of its source) as its upload decided. Answers
    /// whether it was resolved.
    fn resolve(&mut self, flow: &mut Flow<'_>) -> Result<bool, Error> {
        let Some(w) = flow.walk.as_ref() else {
            return Ok(false);
        };
        let Some(&spot) = w.closing.last() else {
            return Ok(false);
        };
        let seq = w.seq;
        let at = flow
            .pending
            .binary_search_by_key(&seq, |p| p.seq)
            .map_err(|_| Error::Io("an archive's walk lost its object".into()))?;
        let p = &flow.pending[at];
        let start = spot.map_or(0, |u| u + 1);
        let after = p.unit.get(start..).unwrap_or_default();
        if after
            .iter()
            .any(|e| matches!(e, UnitEvent::Line(l) if unsettled(&l.upload)))
        {
            return Ok(false);
        }
        let (number, chain_len) = match spot {
            None => (0, 0),
            Some(u) => {
                let number = p.line_at.binary_search(&u).map_or(usize::MAX, |k| k + 1);
                let chain = match p.unit.get(u) {
                    Some(UnitEvent::Line(l)) => l.item.chain.len(),
                    _ => 0,
                };
                (number, chain)
            }
        };
        let flagged = after.iter().any(
            |e| matches!(e, UnitEvent::Flag { target, flag } if *target == number && breaks(*flag)),
        );
        // Its direct members, every one held, counted with their bytes ([`complete`]); else none.
        let members_held = after
            .iter()
            .filter_map(|e| match e {
                UnitEvent::Line(l) if l.item.chain.len() == chain_len + 1 => Some(l),
                _ => None,
            })
            .try_fold((0u64, 0u64), |(n, bytes), l| {
                match (&l.outcome, &l.upload) {
                    (
                        Outcome::Decided {
                            verdict, metrics, ..
                        },
                        Upload::None | Upload::Finished(Ok(())),
                    ) if held_verdict(*verdict) => Some((n + 1, bytes + metrics.size)),
                    _ => None,
                }
            });
        let dry = self.dry();
        let p = &mut flow.pending[at];
        let reopen = spot.is_none().then(|| p.obj.key.clone());
        let (outcome, upload) = match spot {
            None => (&mut p.outcome, &mut p.upload),
            Some(u) => match p.unit.get_mut(u) {
                Some(UnitEvent::Line(l)) => (&mut l.outcome, &mut l.upload),
                _ => return Err(Error::Io("an archive's walk lost a held zip".into())),
            },
        };
        let Upload::Held(held) = std::mem::replace(upload, Upload::None) else {
            if let Some(w) = flow.walk.as_mut() {
                w.closing.pop();
            }
            return Ok(true);
        };
        let Outcome::Decided {
            metrics,
            verdict,
            reason,
            r2_key,
            fate,
            ..
        } = outcome
        else {
            return Err(Error::Io("a held zip was not decided".into()));
        };
        let sha = metrics.sha256.clone();
        // Held though R2 holds it: a zip kept whole by an earlier run, opened again.
        let reopened = *verdict == Verdict::Duplicate;
        let proof = members_held.filter(|_| !held.broken && !flagged);
        if let Some((members, member_bytes)) = proof {
            *verdict = Verdict::NotKept;
            *reason = Reason::Extracted;
            *r2_key = None;
            self.dropped.insert(sha);
            fate.get_or_insert_with(Fate::default).extracted = Some(Extracted {
                members,
                member_bytes,
                reopened,
            });
        } else if reopened || dry {
            // Still not opened completely: R2 already holds it whole (or a dry run writes
            // nothing).
            self.seen.insert(sha);
        } else if let Some(key) = r2_key.clone() {
            let id = match spot {
                None => PutId::Top(seq),
                Some(u) => PutId::Member(seq, u),
            };
            let task = Task::Put {
                id,
                key,
                file: held.file,
                metrics: metrics.clone(),
                reopen,
                keep: false,
            };
            if flow.tasks.send(task).is_ok() {
                self.seen.insert(sha.clone());
                flow.uploading.insert(sha, id);
                *upload = Upload::InFlight;
            } else {
                *upload = Upload::Finished(Err(Error::Io("the worker pool ended".into())));
            }
        }
        if let Some(w) = flow.walk.as_mut() {
            w.closing.pop();
        }
        Ok(true)
    }

    /// Decides every object and member read so far that is next in order: while an archive is
    /// walked, its members; else the listed objects.
    fn decide_ready(&mut self, flow: &mut Flow<'_>) -> Result<(), Error> {
        self.request_lookups(flow);
        while !self.exhausted {
            if flow.walk.is_some() {
                // Listed objects after an archive are decided after its members.
                self.decide_walk(flow)?;
                self.drain(&mut flow.pending)?;
                if flow.walk.is_some() {
                    break;
                }
                continue;
            }
            let Some(entry) = flow.reading.first_entry() else {
                break;
            };
            let seq = *entry.key();
            // Unchanged: recorded in order without reading, once an upload of the same blob
            // before it has its result (as the serial engine has it by then).
            if let Some(k) = &entry.get().2 {
                if flow.uploading.contains_key(&k.sha256) {
                    break;
                }
                let (obj, _, known) = entry.remove();
                let Some(k) = known else { break };
                self.seen.insert(k.sha256.clone());
                let p = Pending::plain(seq, obj, 0, Outcome::Unchanged(k), Upload::None);
                flow.pending.push_back(p);
                self.drain(&mut flow.pending)?;
                continue;
            }
            let (waits, unanswered) = match &entry.get().1 {
                ReadState::Waiting => break,
                ReadState::Staged(Ok(staged)) => {
                    let sha = &staged.metrics.sha256;
                    (
                        flow.uploading.contains_key(sha),
                        !self.known(sha) && !flow.hints.contains_key(sha),
                    )
                }
                _ => (false, false),
            };
            // The same blob is uploading: its result decides whether this one is canonical.
            // A first sighting waits for its existence answer.
            if waits || unanswered {
                break;
            }
            let (obj, state, _) = entry.remove();
            match state {
                ReadState::Waiting => break,
                ReadState::Skipped(flag) => {
                    let skipped = Outcome::Skipped(vec![flag]);
                    flow.pending
                        .push_back(Pending::plain(seq, obj, 0, skipped, Upload::None));
                }
                ReadState::Staged(Ok(staged)) => {
                    let bytes_read = staged.metrics.size;
                    let sha = staged.metrics.sha256.clone();
                    let reopen = Some(obj.key.clone());
                    let redo = self.redoes(&obj.key);
                    let (outcome, upload, kept) = self.decide_staged(
                        flow,
                        PutId::Top(seq),
                        staged,
                        Vec::new(),
                        0,
                        reopen,
                        redo,
                    );
                    let deferred = matches!(outcome, Outcome::Decided { fate: None, .. });
                    // Decided: only an upload still holds the worker's resources.
                    if !matches!(upload, Upload::InFlight) {
                        flow.slots.release(seq);
                    }
                    flow.pending
                        .push_back(Pending::plain(seq, obj, bytes_read, outcome, upload));
                    if let Some(file) = kept {
                        self.start_walk(flow, seq, file, sha)?;
                    } else if deferred {
                        // Its upload decides whether it is opened; nothing after it is decided
                        // until then.
                        flow.walk = Some(Walk {
                            seq,
                            answers: None,
                            queue: VecDeque::new(),
                            asking: None,
                            closing: Vec::new(),
                        });
                    }
                }
                ReadState::Staged(Err(e)) | ReadState::HeadFailed(e) => {
                    flow.slots.release(seq);
                    let failed = Outcome::Failed(None, Vec::new(), e);
                    flow.pending
                        .push_back(Pending::plain(seq, obj, 0, failed, Upload::None));
                }
            }
            self.drain(&mut flow.pending)?;
        }
        // Answers consumed above may leave a waiting first sighting with none: ask now.
        self.request_lookups(flow);
        Ok(())
    }

    /// Room in the spool for a listed object of `size` bytes, sent to be read in listing order
    /// (docs/plans/ingest-stall.md, spool admission): none needed for one staged in memory or
    /// larger than the spool (hashed while streaming, `over_spool`), else its whole size reserved
    /// now, or it waits.
    fn admit(&self, size: u64) -> Admit {
        let r = self.r;
        if size <= r.spool.memory_limit() {
            return Admit::Free;
        }
        let capacity = r.spool.capacity();
        if size > capacity {
            return Admit::Free;
        }
        match self.sh.admission.try_listed(size, capacity) {
            Some(t) => Admit::Reserved(t),
            None => Admit::Wait,
        }
    }

    /// While the oldest unsent object waits for room, sends the objects behind it that need no
    /// spool file (`may_spool` false: staged in memory, else hashed only) while the window
    /// keeps a slot for it.
    fn read_ahead(
        &self,
        flow: &mut Flow<'_>,
        unsent: &mut VecDeque<u64>,
        window: usize,
        big_window: usize,
    ) -> Result<(), Error> {
        let limit = self.r.spool.memory_limit().min(LARGE_BYTES);
        let mut i = 1;
        while i < unsent.len().min(READ_AHEAD_SCAN) && flow.slots.active.len() + 1 < window {
            let seq = unsent[i];
            let Some((obj, _, _)) = flow.reading.get(&seq) else {
                unsent.remove(i);
                continue;
            };
            let is_big = obj.size > SMALL_BYTES;
            if obj.size > limit || (is_big && flow.slots.big.len() + 1 >= big_window) {
                i += 1;
                continue;
            }
            flow.tasks
                .send(Task::Stage {
                    seq,
                    key: obj.key.clone(),
                    size: obj.size,
                    ticket: None,
                    may_spool: false,
                })
                .map_err(|_| Error::Io("the worker pool ended".into()))?;
            flow.slots.active.insert(seq);
            if is_big {
                flow.slots.big.insert(seq);
            }
            unsent.remove(i);
        }
        Ok(())
    }

    /// The coordinator of the parallel engine: lists ahead, hands reads and uploads to the
    /// pool, and decides and records in listing order. Answers whether a stop ended it.
    ///
    /// Two bounds (docs/plans/ingest-head-of-line.md): `window` objects at most hold a worker's
    /// resources (read, waiting for their decision, or uploading), `large` of them at most large
    /// ones; and `backlog` objects at most are held between listing and recording. An object
    /// decided while an earlier one still uploads holds no resources, so a slow upload at the
    /// head of the order no longer stops the objects behind it from being read and decided;
    /// they wait only to be recorded, and the checkpoint never passes an unrecorded object.
    /// Objects are sent to be read in listing order, so the oldest unfinished object always
    /// holds, or is next for, a slot.
    #[allow(clippy::too_many_arguments)]
    fn coordinate(
        &mut self,
        window: usize,
        big_window: usize,
        large: usize,
        backlog: usize,
        tasks: mpsc::Sender<Task>,
        done: mpsc::Receiver<Done>,
        pages: mpsc::Receiver<Listed>,
        lookups: Lookups,
        credits: &Credits,
    ) -> Result<bool, Error> {
        let r = self.r;
        let stages = &self.sh.stages;
        let mut queue = VecDeque::new();
        let mut listing = true;
        let mut first = true;
        let mut list_error = None;
        let mut stopping = false;
        let mut next_seq = 0u64;
        let mut flow = Flow {
            reading: BTreeMap::new(),
            pending: VecDeque::new(),
            uploading: HashMap::new(),
            hints: HashMap::new(),
            tasks,
            lookups,
            slots: Slots::default(),
            walk: None,
            credits,
        };
        // Objects in the backlog still to be sent to be read, in listing order.
        let mut unsent: VecDeque<u64> = VecDeque::new();
        loop {
            if !stopping && r.stop.load(Ordering::SeqCst) {
                stopping = true;
                queue.clear();
                // Objects not yet sent to be read are left for a continuation, with everything
                // listed after them: the checkpoint never passes them.
                if let Some(&first_unsent) = unsent.front() {
                    flow.reading.split_off(&first_unsent);
                    unsent.clear();
                }
                // Record the finished watermark at once: a host that stops the container soon
                // after SIGTERM leaves a checkpoint and a `stopped` status to continue from, not
                // the last part boundary and a `running` status (docs/plans/ingest-bytes.md).
                // The objects still in flight finish and are recorded after it, as before.
                self.checkpoint()?;
                self.status(RunState::Stopped);
            }
            while listing && !stopping && queue.len() < window {
                let idle = queue.is_empty() && flow.reading.is_empty() && flow.pending.is_empty();
                let got = if idle {
                    let at = r.clock.now_us();
                    let page = pages.recv().map_err(|_| TryRecvError::Disconnected);
                    stages.wait(Stage::CoordinatorWait, r.clock.now_us().saturating_sub(at));
                    page
                } else {
                    pages.try_recv()
                };
                match got {
                    Ok(Ok((candidates, mut known))) => {
                        if first {
                            first = false;
                            self.status(RunState::Running);
                        }
                        queue.extend(candidates.into_iter().map(|candidate| {
                            let k = known.remove(&candidate.object.key);
                            (candidate, k)
                        }));
                    }
                    // Objects listed before the failure are still finished, as serially.
                    Ok(Err(e)) => {
                        list_error = Some(e);
                        listing = false;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => listing = false,
                }
            }
            // Into the backlog: an unchanged or too-large object needs no read.
            while !stopping && flow.reading.len() + flow.pending.len() < backlog {
                let Some((
                    Candidate {
                        object: obj,
                        head_error,
                    },
                    known,
                )) = queue.pop_front()
                else {
                    break;
                };
                let state = if let Some(e) = head_error {
                    ReadState::HeadFailed(e)
                } else if known.is_some() {
                    ReadState::Waiting // Already decided by the index.
                } else if too_large(r, obj.size) {
                    ReadState::Skipped(Flag::TooLarge)
                } else if self.sh.transformed(r, &obj.key) {
                    ReadState::Skipped(Flag::Transformed)
                } else {
                    unsent.push_back(next_seq);
                    ReadState::Waiting
                };
                flow.reading.insert(next_seq, (obj, state, known));
                next_seq += 1;
            }
            // To the pool, in listing order, while the window (and, for a large object, the
            // large-object bound) has room, and an object staged on disk has room reserved in
            // the spool (docs/plans/ingest-stall.md, spool admission).
            let mut room_blocked = false;
            while let Some(&seq) = unsent.front() {
                if flow.slots.active.len() >= window {
                    break;
                }
                let Some((obj, _, _)) = flow.reading.get(&seq) else {
                    unsent.pop_front();
                    continue;
                };
                let is_large = obj.size > LARGE_BYTES;
                if is_large && flow.slots.large.len() >= large {
                    break;
                }
                // Only small objects use the room past the job's own window.
                let is_big = obj.size > SMALL_BYTES;
                if is_big && flow.slots.big.len() >= big_window {
                    break;
                }
                let ticket = match self.admit(obj.size) {
                    Admit::Free => None,
                    Admit::Reserved(t) => Some(t),
                    Admit::Wait => {
                        room_blocked = true;
                        break;
                    }
                };
                flow.tasks
                    .send(Task::Stage {
                        seq,
                        key: obj.key.clone(),
                        size: obj.size,
                        ticket,
                        may_spool: true,
                    })
                    .map_err(|_| Error::Io("the worker pool ended".into()))?;
                flow.slots.active.insert(seq);
                if is_large {
                    flow.slots.large.insert(seq);
                }
                if is_big {
                    flow.slots.big.insert(seq);
                }
                unsent.pop_front();
            }
            if room_blocked {
                // The oldest unsent object waits for the room the objects before it hold. Objects
                // behind it that need no spool file (staged in memory, or else hashed only) are
                // read meanwhile, leaving it a slot: they never take room it waits for.
                self.read_ahead(&mut flow, &mut unsent, window, big_window)?;
            }
            stages.peak(Peak::SpoolReserved, self.sh.admission.peak());
            stages.peak(Peak::LargeInFlight, flow.slots.large.len() as u64);
            stages.peak(
                Peak::Backlog,
                (flow.reading.len() + flow.pending.len()) as u64,
            );
            self.decide_ready(&mut flow)?;
            self.drain(&mut flow.pending)?;
            if self.exhausted {
                return Ok(true);
            }
            // The status on a timer, whatever is recorded: a giant file at the head of the
            // order otherwise silences it for as long as it takes (docs/plans/ingest-stall.md).
            self.sh.watch.flight(
                flow.slots.active.len(),
                flow.slots.large.len(),
                flow.reading.len() + flow.pending.len(),
            );
            if r.clock.now_ms() - self.last_status_ms >= STATUS_EVERY_MS {
                self.status(if stopping {
                    RunState::Stopped
                } else {
                    RunState::Running
                });
            }
            if flow.reading.is_empty() && flow.pending.is_empty() {
                if (queue.is_empty() || stopping) && (!listing || stopping) {
                    if let Some(e) = list_error {
                        return Err(e);
                    }
                    return Ok(stopping || r.stop.load(Ordering::SeqCst));
                }
                continue;
            }
            let waiting = if flow.reading.len() + flow.pending.len() >= backlog {
                Stage::HeadBlocked
            } else if flow.slots.active.len() >= window || !unsent.is_empty() {
                Stage::WindowFull
            } else {
                Stage::CoordinatorWait
            };
            let at = r.clock.now_us();
            let got = done.recv_timeout(Duration::from_millis(200));
            stages.wait(waiting, r.clock.now_us().saturating_sub(at));
            let mut next = match got {
                Ok(d) => Some(d),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Error::Io("the worker pool ended".into()));
                }
            };
            if next.is_some() {
                // A worker finished something: the run is moving.
                self.sh.watch.moved(r.clock.now_ms());
            }
            while let Some(d) = next {
                match d {
                    Done::Staged { seq, result } => {
                        if let Some(entry) = flow.reading.get_mut(&seq) {
                            entry.1 = ReadState::Staged(result);
                        }
                    }
                    Done::Put { id, result, file } => self.put_done(&mut flow, id, result, file)?,
                    Done::Walk { seq, event } => {
                        if let Some(w) = flow.walk.as_mut()
                            && w.seq == seq
                        {
                            w.queue.push_back(*event);
                        }
                    }
                    Done::Looked { answers } => {
                        flow.lookups.in_flight = flow.lookups.in_flight.saturating_sub(1);
                        for (sha, answer) in answers {
                            flow.lookups.asked.remove(&sha);
                            flow.hints.insert(sha, answer);
                        }
                    }
                }
                next = done.try_recv().ok();
            }
        }
    }

    /// [`Engine::drive`] for a job of `threads`, over [`workers`] worker threads.
    fn drive_parallel(&mut self, threads: usize) -> Result<bool, Error> {
        let workers = workers(threads as u32);
        let r = self.r;
        let after = self.after_key.clone();
        let (task_tx, task_rx) = mpsc::channel::<Task>();
        let task_rx = Mutex::new(task_rx);
        let (done_tx, done_rx) = mpsc::channel::<Done>();
        // One page listed ahead of the one being worked on.
        let (page_tx, page_rx) = mpsc::sync_channel::<Listed>(1);
        let (lookup_tx, lookup_rx) = mpsc::channel::<Vec<String>>();
        let lookup_rx = Mutex::new(lookup_rx);
        let lookup_threads = (workers / 8).clamp(2, MAX_LOOKUPS);
        let cancel = AtomicBool::new(false);
        let sh = self.sh;
        let window = workers * WINDOW_PER_THREAD;
        let big_window = threads * WINDOW_PER_THREAD;
        let large = (threads / 4).clamp(1, MAX_LARGE);
        // Archive members extracted and not yet finished share the job's window's bounds.
        let credits = Credits::new(big_window, large);
        let gate = Gate::new(threads);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let done = done_tx.clone();
                let (tasks, cancel, credits, gate) = (&task_rx, &cancel, &credits, &gate);
                scope.spawn(move || worker(r, sh, tasks, done, cancel, credits, gate));
            }
            for _ in 0..lookup_threads {
                let done = done_tx.clone();
                let (batches, cancel) = (&lookup_rx, &cancel);
                scope.spawn(move || looker(r, sh, batches, done, cancel));
            }
            drop(done_tx);
            scope.spawn(move || {
                let mut input = Input::new(r.job, after.as_deref());
                while let Some(page) = input.next(r, sh) {
                    if page_tx.send(page).is_err() || r.stop.load(Ordering::SeqCst) {
                        return;
                    }
                }
            });
            let lookups = Lookups {
                tx: lookup_tx,
                threads: lookup_threads,
                in_flight: 0,
                asked: HashSet::new(),
            };
            let ended = self.coordinate(
                window,
                big_window,
                large,
                (threads * BACKLOG_PER_THREAD).min(MAX_BACKLOG),
                task_tx,
                done_rx,
                page_rx,
                lookups,
                &credits,
            );
            // Queued work is not needed once the coordinator has ended.
            cancel.store(true, Ordering::SeqCst);
            ended
        })
    }

    /// Writes the open lines, if any, as manifest parts, then the checkpoint that covers them.
    ///
    /// The open lines end at a listed object's end, but one archive can hold more lines than a
    /// part takes, so they are split into parts of at most [`PART_LINES`] lines and
    /// [`PART_BYTES`] bytes. A part that ends inside an object is followed at once by a
    /// checkpoint naming the next part's number with the resume key and counters of the last
    /// object fully written, and the object it stopped inside ([`Checkpoint::inside`]): a run
    /// stopped there records that object again whole into new parts, opening its archives though
    /// R2 now holds them, so it never writes a written (immutable) part again and never counts
    /// the object twice. The lines of the parts it abandoned stay, with the same ids its redo
    /// writes (a line's id is stable: a line written twice is one sighting).
    fn checkpoint(&mut self) -> Result<(), Error> {
        if !self.lines.is_empty() {
            let lines = std::mem::take(&mut self.lines);
            self.part_bytes = 0;
            let mut parts: Vec<(String, usize)> = Vec::new();
            let mut body = String::new();
            let mut count = 0usize;
            // A part is cut only inside the object being recorded: the whole objects before
            // it are under a part's lines and bytes, or the last object would have closed it.
            for (i, l) in lines.iter().enumerate() {
                let text = serde_json::to_string(l).map_err(|e| Error::Io(e.to_string()))?;
                if i >= self.settled_lines
                    && count > 0
                    && (count >= PART_LINES || body.len() + text.len() + 1 > PART_BYTES)
                {
                    parts.push((std::mem::take(&mut body), i));
                    count = 0;
                }
                body.push_str(&text);
                body.push('\n');
                count += 1;
            }
            parts.push((body, lines.len()));
            let last = parts.len() - 1;
            for (n, (body, end)) in parts.into_iter().enumerate() {
                self.put_part(&body)?;
                if n < last {
                    let mut mark = self.settled.clone();
                    if let Some(l) = lines
                        .get(self.settled_lines)
                        .filter(|_| end > self.settled_lines)
                    {
                        mark.inside = Some(l.origin.key.clone());
                    }
                    self.put_checkpoint(mark)?;
                }
            }
        }
        let now = self.mark();
        self.put_checkpoint(now)?;
        self.settle();
        Ok(())
    }

    /// Writes manifest part `seq` and moves to the next.
    fn put_part(&mut self, body: &str) -> Result<(), Error> {
        let r = self.r;
        let key = part_key(&r.job.run, self.seq);
        let size = body.len() as u64;
        retry_control(r.clock, || {
            self.sh.timed(r, Stage::Control, size, || {
                r.dest
                    .put_object(&key, body.as_bytes(), "application/x-ndjson")
            })
        })
        .inspect_err(|_| self.control_failed = true)?;
        self.seq += 1;
        Ok(())
    }

    /// Writes the checkpoint: the next part's number, with `mark`.
    fn put_checkpoint(&mut self, mark: Mark) -> Result<(), Error> {
        let r = self.r;
        let cp = Checkpoint {
            seq: self.seq,
            after_key: mark.after_key,
            counters: mark.counters,
            inside: mark.inside,
        };
        let body = serde_json::to_vec(&cp).map_err(|e| Error::Io(e.to_string()))?;
        let key = checkpoint_key(&r.job.run);
        let size = body.len() as u64;
        let sh = self.sh;
        retry_control(r.clock, || {
            sh.timed(r, Stage::Control, size, || {
                r.dest.put_object(&key, &body, "application/json")
            })
        })
        .inspect_err(|_| self.control_failed = true)
    }

    /// This session's stage timings.
    fn timings(&self) -> crate::timing::Timings {
        let r = self.r;
        let elapsed = r.clock.now_us().saturating_sub(self.started_us) / 1000;
        let mut t = self.sh.stages.snapshot(
            r.job.threads.clamp(1, MAX_THREADS as u32),
            workers(r.job.threads) as u32,
            elapsed,
        );
        t.parts_in_flight_max = r.dest.parts_in_flight_max();
        t.managed_source = r.source.managed_source_timings();
        t.source_retries = r.source.source_retries();
        t.destination_retries = r.dest.destination_retries();
        t
    }

    /// Writes `status.json`. A failed write is noted, not fatal.
    fn status(&mut self, state: RunState) {
        let r = self.r;
        let now = r.clock.now_ms();
        self.last_status_ms = now;
        let secs = ((now - self.started_ms) as f64 / 1000.0).max(0.001);
        let read = self.counters.bytes_read.saturating_sub(self.base_read);
        let st = Status {
            run: r.job.run.clone(),
            state,
            dry_run: r.job.dry_run,
            counters: self.counters.clone(),
            started_ms: self.started_ms,
            updated_ms: now,
            read_rate: read as f64 / secs,
            eta_s: None,
            last_error: self.last_error.clone(),
            timings: Some(self.timings()),
            activity: Some(self.sh.watch.activity()),
            log: if state == RunState::Failed {
                self.sh.watch.tail()
            } else {
                Vec::new()
            },
        };
        let sh = self.sh;
        let mut failed = None;
        // Through the watch, so a watchdog's terminal status and this one never interleave.
        sh.watch.write_status(st, |st| {
            let Ok(body) = serde_json::to_vec(st) else {
                return false;
            };
            let key = status_key(&r.job.run);
            let size = body.len() as u64;
            match retry_control(r.clock, || {
                sh.timed(r, Stage::Control, size, || {
                    r.dest.put_object(&key, &body, "application/json")
                })
            }) {
                Ok(()) => true,
                Err(e) => {
                    failed = Some(self.error_text(&e));
                    false
                }
            }
        });
        if let Some(e) = failed {
            self.last_error = Some(e);
        }
    }

    /// Lists and handles every object after the checkpoint. Answers whether a stop ended it.
    /// With more than one thread the parallel engine makes the same decisions in the same order.
    fn drive(&mut self) -> Result<bool, Error> {
        let r = self.r;
        let threads = (r.job.threads as usize).min(MAX_THREADS);
        if threads > 1 {
            return self.drive_parallel(threads);
        }
        let after = self.after_key.clone();
        let mut input = Input::new(r.job, after.as_deref());
        let mut first = true;
        while let Some(page) = input.next(r, self.sh) {
            let (candidates, known) = page?;
            if first {
                first = false;
                self.status(RunState::Running);
            }
            for Candidate {
                object: obj,
                head_error,
            } in candidates
            {
                if r.stop.load(Ordering::SeqCst) {
                    return Ok(true);
                }
                if let Some(e) = head_error {
                    self.object_staged(&obj, Err(e));
                } else if let Some(k) = known.get(&obj.key) {
                    self.object_unchanged(&obj, k);
                } else {
                    self.object(&obj);
                }
                if self.exhausted {
                    return Ok(true);
                }
                self.after_object()?;
            }
        }
        Ok(r.stop.load(Ordering::SeqCst))
    }

    /// The report for the state the run ended in.
    fn report(&self, state: RunState) -> Report {
        let mut top: Vec<(String, u64, u64)> = self
            .dups
            .iter()
            .filter(|(_, (n, _))| *n >= 2)
            .map(|(sha, (n, size))| (sha.clone(), *n, *size))
            .collect();
        top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top.truncate(50);
        let finished_ms = self.r.clock.now_ms();
        let elapsed = finished_ms.saturating_sub(self.started_ms);
        let rate = |n: u64| {
            if elapsed > 0 {
                n as f64 * 1000.0 / elapsed as f64
            } else {
                0.0
            }
        };
        Report {
            run: self.r.job.run.clone(),
            state,
            dry_run: self.r.job.dry_run,
            counters: self.counters.clone(),
            flags: self.flags.iter().map(|(f, n)| (*f, *n)).collect(),
            conflicts: self.conflicts.clone(),
            failures: self.failures.clone(),
            not_opened: self.not_opened.clone(),
            top_duplicates: top,
            started_ms: self.started_ms,
            finished_ms,
            // Unchanged objects were not read: a rate for later estimates counts read ones.
            files_per_s: rate(
                (self.counters.listed.saturating_sub(self.counters.unchanged))
                    .saturating_sub(self.base_listed),
            ),
            bytes_per_s: rate(self.counters.bytes_read.saturating_sub(self.base_read)),
            continues: self.r.job.resume.as_ref().map(|r| r.run.clone()),
            too_large: self.too_large.clone(),
            budget_spent: self.exhausted,
            timings: Some(self.timings()),
            error: if state == RunState::Failed {
                self.last_error.clone()
            } else {
                None
            },
        }
    }

    /// Ends a run that failed with `err` (docs/plans/ingest-stall.md): writes what it recorded
    /// (whole listed objects, as a checkpoint covers them, unless a manifest or checkpoint write
    /// is what failed: its lines may be half written, and the last checkpoint stands), then,
    /// when `last` (the session is the run's last: [`run_last`]), `report.json` with its
    /// counters, state `failed` and the error, then the failed status. Each write is best
    /// effort: the run has failed already.
    fn fail_run(&mut self, err: &Error, last: bool) {
        let r = self.r;
        let message = self.error_text(err);
        self.sh.watch.log(&format!("the run failed: {message}"));
        self.last_error = Some(message);
        if !self.control_failed && self.checkpoint().is_err() {
            self.sh
                .watch
                .log("its last lines could not be written: the checkpoint before them stands");
        }
        let mut report = self.report(RunState::Failed);
        if !last {
            // Another session of this run may still write its report (create-only).
        } else if let Ok(body) = bounded_report(&mut report) {
            let key = report_key(&r.job.run);
            if retry_control(r.clock, || {
                r.dest.put_object(&key, &body, "application/json")
            })
            .is_err()
            {
                self.sh.watch.log("its failed report could not be written");
            }
        }
        self.status(RunState::Failed);
    }

    /// The whole run after the engine is set up.
    fn go(&mut self) -> Result<Report, Error> {
        let r = self.r;
        self.status(RunState::Listing);
        let stopped = self.drive()?;
        self.checkpoint()?;
        let state = if stopped {
            RunState::Stopped
        } else {
            RunState::Done
        };
        let mut report = self.report(state);
        let body = bounded_report(&mut report)?;
        let key = report_key(&r.job.run);
        retry_control(r.clock, || {
            r.dest.put_object(&key, &body, "application/json")
        })?;
        self.status(state);
        Ok(report)
    }
}

/// The report's JSON within [`PART_BYTES`]: while it is over, the longest of its line lists
/// (conflicts, failures, not opened, too large) is halved. Lines are at most
/// [`crate::manifest::LINE_BYTES`] each, so only a report of very long lines is ever cut.
fn bounded_report(report: &mut Report) -> Result<Vec<u8>, Error> {
    loop {
        let body = serde_json::to_vec(&*report).map_err(|e| Error::Io(e.to_string()))?;
        if body.len() <= PART_BYTES {
            return Ok(body);
        }
        let longest = [
            &mut report.conflicts,
            &mut report.failures,
            &mut report.not_opened,
            &mut report.too_large,
        ]
        .into_iter()
        .max_by_key(|l| l.len());
        match longest {
            Some(l) if !l.is_empty() => l.truncate(l.len() / 2),
            _ => return Ok(body),
        }
    }
}

/// Runs the job to its end (or a stop), resuming from `checkpoint.json` if there is one (else
/// from the checkpoint of the run it continues, `job.resume`), and answers the report it wrote.
///
/// With `job.threads` above one, workers read, hash and upload while one coordinator decides in
/// listing order (docs/plans/ingest-throughput.md); the decisions, counters, manifest and report
/// are those of the serial engine. After a resume the report's
/// flag counts, lists and duplicate groups cover only this session, while its counters carry
/// on from the checkpoint. A dry run remembers would-be uploads, so a repeat is a duplicate.
pub fn run(run: &Run<'_>) -> Result<Report, Error> {
    session(run, false)
}

/// [`run`] for a session that is its run's last, as the runner's is (a later session goes on as
/// a continuation, a run of its own): a failed one also writes `report.json`, state `failed`,
/// with the counters of what it recorded (which its checkpoint covers) and the error, so the
/// run's audit reads real counts (docs/plans/ingest-stall.md). The report is create-only in the
/// managed destination, so a session the same run could resume after must not write it.
pub fn run_last(run: &Run<'_>) -> Result<Report, Error> {
    session(run, true)
}

/// [`run`], and when `last`, [`run_last`].
fn session(run: &Run<'_>, last: bool) -> Result<Report, Error> {
    run.job
        .reopen_kept_archives
        .validate(run.job.keep_archives)
        .map_err(|why| Error::Config(why.into()))?;
    let started = run.clock.now_ms();
    let checkpoint = retry_control(run.clock, || {
        run.dest.get_object(&checkpoint_key(&run.job.run))
    })
    .map_err(|_| Error::Dest("the ingest checkpoint could not be read".into()))
    .and_then(|body| {
        body.map(|bytes| {
            serde_json::from_slice::<Checkpoint>(&bytes)
                .map_err(|_| Error::Io("checkpoint.json is not readable".into()))
        })
        .transpose()
    });
    let cp = match checkpoint.inspect_err(|error| {
        let status = Status::startup_failed(
            &run.job.run,
            run.job.dry_run,
            started,
            run.clock.now_ms(),
            &error.to_string(),
        );
        if let Ok(body) = serde_json::to_vec(&status) {
            let _ = run
                .dest
                .put_object(&status_key(&run.job.run), &body, "application/json");
        }
    })? {
        Some(checkpoint) => checkpoint,
        // A continuation starts its own manifest at part 0 from the checkpoint it was given.
        // A fenced resume (an `only_over` run) starts from the beginning.
        None => run
            .job
            .resume
            .as_ref()
            .filter(|r| !(run.job.picks_up() && crate::manifest::is_fenced(r)))
            .map_or_else(Checkpoint::default, |r| Checkpoint {
                seq: 0,
                ..r.checkpoint.clone()
            }),
    };
    let now = run.clock.now_ms();
    let watch = run
        .watch
        .clone()
        .unwrap_or_else(|| Arc::new(crate::watch::Watch::new(now, false)));
    watch.moved(now);
    let shared = Shared::new(watch);
    let mark = Mark {
        after_key: cp.after_key.clone(),
        counters: cp.counters.clone(),
        inside: cp.inside.clone(),
    };
    let mut e = Engine {
        r: run,
        sh: &shared,
        started_us: run.clock.now_us(),
        base_read: cp.counters.bytes_read,
        base_listed: cp.counters.listed.saturating_sub(cp.counters.unchanged),
        counters: cp.counters,
        seq: cp.seq,
        after_key: cp.after_key,
        seen: HashSet::new(),
        dropped: HashSet::new(),
        names: HashMap::new(),
        sims: Vec::new(),
        lines: Vec::new(),
        part_bytes: 0,
        redo: mark.inside.clone(),
        settled: mark,
        settled_lines: 0,
        flags: BTreeMap::new(),
        conflicts: Vec::new(),
        failures: Vec::new(),
        not_opened: Vec::new(),
        too_large: Vec::new(),
        exhausted: false,
        dups: HashMap::new(),
        started_ms: now,
        last_status_ms: now,
        last_error: None,
        control_failed: false,
    };
    match e.go() {
        Ok(report) => Ok(report),
        Err(err) => {
            e.fail_run(&err, last);
            Err(err)
        }
    }
}
