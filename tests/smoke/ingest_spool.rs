//! Spool admission (docs/plans/ingest-stall.md): room in the spool is reserved before an object
//! or an archive member is written to it, so large objects wait for room instead of filling the
//! disk together; a member larger than the whole spool fails unread; large failures give their
//! room back and never freeze the in-order recorder; a failed run still writes its report.

use super::*;
use pigeon_ingest::archive::Flag;
use pigeon_ingest::engine::run_last;
use pigeon_ingest::manifest::{Checkpoint, RunState, Status, report_key, status_key};
use pigeon_ingest::watch::Watch;
use std::time::{Duration, Instant};

const MIB: u64 = 1024 * 1024;
/// The block generated objects are cut from.
const BLOCK: usize = 64 * 1024;

/// A generated object's bytes from `at`: a pseudo-random block, shifted and masked by the key,
/// so objects differ and compress poorly.
fn fill(seed: u64, block: &[u8], at: u64, buf: &mut [u8]) {
    for (i, b) in buf.iter_mut().enumerate() {
        let n = at + i as u64;
        *b = block[((n + seed) % BLOCK as u64) as usize]
            ^ ((seed >> 16) as u8)
            ^ ((n / BLOCK as u64) as u8);
    }
}

fn seed_of(key: &str) -> u64 {
    key.bytes()
        .fold(7u64, |h, b| h.wrapping_mul(31).wrapping_add(u64::from(b)))
}

fn block() -> Arc<Vec<u8>> {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    Arc::new(
        (0..BLOCK)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect(),
    )
}

/// How a generated object's read ends.
#[derive(Clone, Copy, PartialEq)]
enum Ends {
    Whole,
    /// Fails after this many bytes, as a disk out of space would.
    NoSpace(u64),
    /// Panics after this many bytes.
    Panics(u64),
}

/// A source of generated objects and of given bytes, listed in key order, read without holding
/// generated ones in memory.
struct Generated {
    objs: BTreeMap<String, (u64, Ends)>,
    given: BTreeMap<String, Vec<u8>>,
    block: Arc<Vec<u8>>,
    page: usize,
    /// Bytes handed out by every read.
    read: Arc<AtomicU64>,
}

impl Generated {
    fn new() -> Self {
        Self {
            objs: BTreeMap::new(),
            given: BTreeMap::new(),
            block: block(),
            page: 250,
            read: Arc::new(AtomicU64::new(0)),
        }
    }
    fn generated(mut self, key: &str, size: u64, ends: Ends) -> Self {
        self.objs.insert(key.to_string(), (size, ends));
        self
    }
    fn given(mut self, key: &str, bytes: Vec<u8>) -> Self {
        self.given.insert(key.to_string(), bytes);
        self
    }
    /// The bytes of generated object `key`.
    fn bytes(&self, key: &str) -> Vec<u8> {
        let mut out = vec![0u8; self.objs[key].0 as usize];
        fill(seed_of(key), &self.block, 0, &mut out);
        out
    }
}

struct GenRead {
    seed: u64,
    block: Arc<Vec<u8>>,
    at: u64,
    size: u64,
    ends: Ends,
    read: Arc<AtomicU64>,
}

impl Read for GenRead {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.ends {
            Ends::NoSpace(after) if self.at >= after => {
                return Err(std::io::Error::other(
                    "No space left on device (os error 28)",
                ));
            }
            Ends::Panics(after) if self.at >= after => panic!("a planted panic mid-read"),
            _ => {}
        }
        let n = (self.size - self.at).min(buf.len() as u64) as usize;
        fill(self.seed, &self.block, self.at, &mut buf[..n]);
        self.at += n as u64;
        self.read.fetch_add(n as u64, Ordering::SeqCst);
        Ok(n)
    }
}

impl Source for Generated {
    fn list(&self, after: Option<&str>, token: Option<&str>) -> Result<Page, Error> {
        let start = token.or(after);
        let sizes = self
            .objs
            .iter()
            .map(|(k, (n, _))| (k, *n))
            .chain(self.given.iter().map(|(k, b)| (k, b.len() as u64)));
        let mut all: Vec<Object> = sizes
            .filter(|(k, _)| start.is_none_or(|s| k.as_str() > s))
            .map(|(k, n)| Object {
                key: k.clone(),
                size: n,
                etag: None,
                modified: None,
            })
            .collect();
        all.sort_by(|a, b| a.key.cmp(&b.key));
        let next = (all.len() > self.page).then(|| all[self.page - 1].key.clone());
        Ok(Page {
            objects: all.into_iter().take(self.page).collect(),
            next,
        })
    }
    fn open(&self, key: &str) -> Result<Box<dyn Read + Send>, Error> {
        if let Some(b) = self.given.get(key) {
            return Ok(Box::new(Cursor::new(b.clone())));
        }
        let (size, ends) = *self
            .objs
            .get(key)
            .ok_or_else(|| Error::Source("no such key".into()))?;
        Ok(Box::new(GenRead {
            seed: seed_of(key),
            block: Arc::clone(&self.block),
            at: 0,
            size,
            ends,
            read: Arc::clone(&self.read),
        }))
    }
}

/// A spool on a disk: it says it holds `capacity` bytes, while its disk really has room for
/// `real` (less when another process fills it); a write past that fails as ENOSPC does.
struct Disk {
    capacity: u64,
    real: u64,
    held: Arc<AtomicU64>,
    /// The most bytes held at once.
    peak: Arc<AtomicU64>,
    /// Bytes ever written.
    written: Arc<AtomicU64>,
    /// Writes refused for want of room.
    refused: Arc<AtomicU64>,
}

impl Disk {
    fn new(capacity: u64) -> Self {
        Self::fuller(capacity, capacity)
    }
    fn fuller(capacity: u64, real: u64) -> Self {
        Self {
            capacity,
            real,
            held: Arc::new(AtomicU64::new(0)),
            peak: Arc::new(AtomicU64::new(0)),
            written: Arc::new(AtomicU64::new(0)),
            refused: Arc::new(AtomicU64::new(0)),
        }
    }
}

struct DiskFile {
    data: Cursor<Vec<u8>>,
    len: u64,
    real: u64,
    held: Arc<AtomicU64>,
    peak: Arc<AtomicU64>,
    written: Arc<AtomicU64>,
    refused: Arc<AtomicU64>,
}

impl Read for DiskFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.data.read(buf)
    }
}

impl std::io::Write for DiskFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let end = self.data.position() + buf.len() as u64;
        let grow = end.saturating_sub(self.len);
        if grow > 0 {
            let now = self.held.fetch_add(grow, Ordering::SeqCst) + grow;
            if now > self.real {
                self.held.fetch_sub(grow, Ordering::SeqCst);
                self.refused.fetch_add(1, Ordering::SeqCst);
                return Err(std::io::Error::other(
                    "No space left on device (os error 28)",
                ));
            }
            self.peak.fetch_max(now, Ordering::SeqCst);
            self.len = end;
        }
        self.written.fetch_add(buf.len() as u64, Ordering::SeqCst);
        self.data.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl std::io::Seek for DiskFile {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.data.seek(to)
    }
}

impl Drop for DiskFile {
    fn drop(&mut self) {
        self.held.fetch_sub(self.len, Ordering::SeqCst);
    }
}

impl Spool for Disk {
    fn create(&self) -> Result<Box<dyn SpoolFile>, Error> {
        Ok(Box::new(DiskFile {
            data: Cursor::new(Vec::new()),
            len: 0,
            real: self.real,
            held: Arc::clone(&self.held),
            peak: Arc::clone(&self.peak),
            written: Arc::clone(&self.written),
            refused: Arc::clone(&self.refused),
        }))
    }
    fn free_bytes(&self) -> u64 {
        self.capacity
            .saturating_sub(self.held.load(Ordering::SeqCst))
    }
    fn capacity(&self) -> u64 {
        self.capacity
    }
}

/// Runs `f` on a thread and fails the suite (it cannot join a hung run) after `secs`.
fn within<T: Send>(secs: u64, what: &str, f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|s| {
        let worker = s.spawn(f);
        let at = Instant::now();
        while !worker.is_finished() {
            if at.elapsed() > Duration::from_secs(secs) {
                eprintln!("{what}: the run hung");
                std::process::exit(101);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        worker.join().unwrap()
    })
}

fn go_on(
    j: &JobSpec,
    src: &dyn Source,
    dest: &dyn Dest,
    disk: &dyn Spool,
) -> Result<Report, Error> {
    run(&Run {
        job: j,
        source: src,
        dest,
        spool: disk,
        clock: &Fixed,
        stop: &AtomicBool::new(false),
        watch: None,
    })
}

/// Four large objects that together need more than the spool holds, then many small ones:
/// before, each was spooled as soon as it was read and two of them filled the disk together
/// (ENOSPC); now each waits for room in listing order while the small ones go on, and the run
/// ends `done` with everything stored and no write refused.
#[test]
fn ingest_spool_admission_waits_for_room_rather_than_failing() {
    let mut src = Generated::new();
    for i in 0..4 {
        src = src.generated(&format!("a-large-{i}"), 20 * MIB + i, Ends::Whole);
    }
    for i in 0..1_500 {
        src = src.generated(&format!("b-small-{i:05}"), 100 + i % 300, Ends::Whole);
    }
    let disk = Disk::new(30 * MIB);
    let dest = MemDest::default();
    let j = job("spool-admission", false, 32);
    let report = within(50, "spool admission", || go_on(&j, &src, &dest, &disk)).unwrap();
    assert_eq!(report.state, RunState::Done);
    assert_eq!(report.counters.listed, 1_504);
    assert_eq!(report.counters.failed, 0, "{:?}", report.failures);
    assert_eq!(report.counters.uploaded, 1_504);
    assert_eq!(
        disk.refused.load(Ordering::SeqCst),
        0,
        "a spool write ran out of room"
    );
    assert!(disk.peak.load(Ordering::SeqCst) <= 30 * MIB);
    let t = report.timings.unwrap();
    assert!(
        t.spool_reserved_max > 20 * MIB && t.spool_reserved_max <= 30 * MIB,
        "{}",
        t.spool_reserved_max
    );
    // The large ones went one at a time; each was read once.
    assert_eq!(
        src.read.load(Ordering::SeqCst),
        report.counters.listed_bytes,
        "an object was read twice"
    );
    for i in 0..4 {
        let bytes = src.bytes(&format!("a-large-{i}"));
        assert_eq!(dest.get(&blob_key(&metrics(&bytes).sha256)), Some(bytes));
    }
    assert_eq!(disk.held.load(Ordering::SeqCst), 0);
}

/// An archive member larger than the whole spool fails at once with the reason, before a byte
/// of it is inflated, in the serial and the parallel engine; the rest of the archive is stored,
/// and the archive itself is kept whole. A listed object larger than the spool is still copied,
/// hashed while streaming and read again, with no byte spooled. The walk's inflating counts as
/// the run's progress.
#[test]
fn ingest_a_member_larger_than_the_spool_fails_unread() {
    let zeros = vec![0u8; 3 * MIB as usize];
    let archive = zip_of(&[("huge.bin", &zeros), ("small.txt", b"a small member\n")]);
    assert!((archive.len() as u64) < MIB);
    let src =
        Generated::new()
            .given("a.zip", archive)
            .generated("b-giant.bin", 2 * MIB, Ends::Whole);
    for threads in [1, 4] {
        let disk = Disk::new(MIB);
        let dest = MemDest::default();
        let j = job(&format!("member-too-large-{threads}"), false, threads);
        let watch = Arc::new(Watch::new(1000, false));
        let report = within(30, "member too large", || {
            run(&Run {
                job: &j,
                source: &src,
                dest: &dest,
                spool: &disk,
                clock: &Fixed,
                stop: &AtomicBool::new(false),
                watch: Some(Arc::clone(&watch)),
            })
        })
        .unwrap();
        assert_eq!(report.state, RunState::Done, "threads {threads}");
        let lines = dest.lines(&j.run);
        let huge = lines
            .iter()
            .find(|l| l.member.as_ref().is_some_and(|m| m.path == "huge.bin"))
            .unwrap();
        assert_eq!(huge.verdict, Verdict::Failed);
        let error = huge.error.clone().unwrap_or_default();
        assert!(
            error.contains(&format!(
                "too large for scratch: {} bytes > spool {} bytes",
                3 * MIB,
                MIB
            )),
            "{error}"
        );
        let small = lines
            .iter()
            .find(|l| l.member.as_ref().is_some_and(|m| m.path == "small.txt"))
            .unwrap();
        assert_eq!(small.verdict, Verdict::Upload);
        // Not a byte of the huge member was inflated: only the small one went to the spool.
        assert!(
            disk.written.load(Ordering::SeqCst) < 1024,
            "{} bytes spooled",
            disk.written.load(Ordering::SeqCst)
        );
        let own = lines
            .iter()
            .find(|l| l.origin.key == "a.zip" && l.member.is_none());
        assert_eq!(
            own.unwrap().verdict,
            Verdict::Upload,
            "the archive is kept whole"
        );
        let giant = lines
            .iter()
            .find(|l| l.origin.key == "b-giant.bin")
            .unwrap();
        assert_eq!(giant.verdict, Verdict::Upload);
        assert!(giant.flags.contains(&Flag::OverSpool));
        assert_eq!(report.counters.failed, 1);
        assert!(watch.activity().bytes_extracted > 0);
        assert_eq!(disk.held.load(Ordering::SeqCst), 0);
    }
}

/// The regression of the stalled DigitalOcean run: large objects that fail part way through
/// their read (out of space, after their tries; one panicking), with archives and many small
/// objects around and after them. Every failure records its line and gives its room back: the
/// run records every object in order and ends `done`, and a last large object that needs nearly
/// the whole spool still gets it. On a disk fuller than the spool was told (another writer),
/// the large objects fail on their writes the same way and the run still ends.
#[test]
fn ingest_large_failures_free_their_room_and_the_run_finishes() {
    let mut src = Generated::new();
    for i in 0..6 {
        let ends = if i == 3 {
            Ends::Panics(2 * MIB)
        } else {
            Ends::NoSpace(4 * MIB)
        };
        src = src.generated(&format!("a-large-{i}"), 18 * MIB + i, ends);
    }
    for i in 0..1_200 {
        src = src.generated(&format!("b-small-{i:05}"), 50 + i % 500, Ends::Whole);
    }
    for i in 0..20 {
        let member = format!("member {}\n", i % 7);
        let archive = zip_of(&[("m.txt", member.as_bytes()), ("n.txt", b"n\n")]);
        src = src.given(&format!("c-archive-{i:02}.zip"), archive);
    }
    src = src.generated("d-last-large", 29 * MIB, Ends::Whole);
    let disk = Disk::new(30 * MIB);
    let dest = MemDest::default();
    let mut j = job("large-failures", false, 32);
    j.keep_archives = false;
    let report = within(50, "large failures", || go_on(&j, &src, &dest, &disk)).unwrap();
    assert_eq!(report.state, RunState::Done);
    assert_eq!(report.counters.listed, 6 + 1_200 + 20 + 1);
    assert_eq!(report.counters.failed, 6, "{:?}", report.failures);
    let errors: Vec<String> = report
        .failures
        .iter()
        .map(|l| l.error.clone().unwrap_or_default())
        .collect();
    assert_eq!(
        errors
            .iter()
            .filter(|e| e.contains("No space left on device"))
            .count(),
        5,
        "{errors:?}"
    );
    assert!(errors.iter().any(|e| e.contains("stopped unexpectedly")));
    let lines = dest.lines(&j.run);
    let keys: Vec<&str> = lines
        .iter()
        .filter(|l| l.member.is_none())
        .map(|l| l.origin.key.as_str())
        .collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted, "lines are recorded in listing order");
    let last = src.bytes("d-last-large");
    assert_eq!(dest.get(&blob_key(&metrics(&last).sha256)), Some(last));
    assert_eq!(disk.held.load(Ordering::SeqCst), 0);
    assert_eq!(disk.refused.load(Ordering::SeqCst), 0);

    // A disk another writer filled: room was reserved, the writes still fail part way.
    let mut src = Generated::new();
    for i in 0..4 {
        src = src.generated(&format!("a-large-{i}"), 18 * MIB + i, Ends::Whole);
    }
    for i in 0..600 {
        src = src.generated(&format!("b-small-{i:05}"), 50 + i % 500, Ends::Whole);
    }
    let disk = Disk::fuller(30 * MIB, 12 * MIB);
    let dest = MemDest::default();
    let j = job("large-failures-full-disk", false, 32);
    let report = within(50, "full disk", || go_on(&j, &src, &dest, &disk)).unwrap();
    assert_eq!(report.state, RunState::Done);
    assert_eq!(report.counters.failed, 4, "{:?}", report.failures);
    assert_eq!(report.counters.uploaded, 600);
    assert!(
        report
            .failures
            .iter()
            .all(|l| l.error.as_deref().unwrap_or("").contains("No space left"))
    );
    assert_eq!(disk.held.load(Ordering::SeqCst), 0);
}

/// A source whose listing fails from its second page on.
struct ListFails<'a> {
    inner: &'a Generated,
    failing: AtomicBool,
}

impl Source for ListFails<'_> {
    fn list(&self, after: Option<&str>, token: Option<&str>) -> Result<Page, Error> {
        if token.is_some() && self.failing.load(Ordering::SeqCst) {
            return Err(Error::Source("the listing broke".into()));
        }
        self.inner.list(after, token)
    }
    fn open(&self, key: &str) -> Result<Box<dyn Read + Send>, Error> {
        self.inner.open(key)
    }
}

/// A runner's run that fails (its listing breaks for good) writes `report.json`: state `failed`,
/// the error, and the counters of what it recorded, which its checkpoint covers; a continuation
/// goes on from that checkpoint and records the rest once. A session its run may resume after
/// (`run`) leaves the create-only report to that resume. The stall watchdog's failed status
/// comes with a failed report too, with the last status's counters.
#[test]
fn ingest_a_failed_run_writes_its_report_and_can_continue() {
    let mut src = Generated::new();
    for i in 0..600 {
        src = src.generated(&format!("k{i:04}"), 10 + i % 90, Ends::Whole);
    }
    src.page = 250;
    let listing = ListFails {
        inner: &src,
        failing: AtomicBool::new(true),
    };
    for threads in [1, 8] {
        let dest = MemDest::default();
        let j = job(&format!("failed-report-{threads}"), false, threads);
        let failed = within(30, "failed run", || {
            run_last(&Run {
                job: &j,
                source: &listing,
                dest: &dest,
                spool: &MemSpool,
                clock: &Fixed,
                stop: &AtomicBool::new(false),
                watch: None,
            })
        });
        assert!(failed.is_err());
        let report: Report =
            serde_json::from_slice(&dest.get(&report_key(&j.run)).expect("a report")).unwrap();
        assert_eq!(report.state, RunState::Failed);
        assert!(
            report
                .error
                .as_deref()
                .unwrap_or("")
                .contains("the listing broke"),
            "{:?}",
            report.error
        );
        assert_eq!(report.counters.listed, 250);
        assert_eq!(report.counters.uploaded, 250);
        let status: Status =
            serde_json::from_slice(&dest.get(&status_key(&j.run)).unwrap()).unwrap();
        assert_eq!(status.state, RunState::Failed);
        assert_eq!(status.counters, report.counters);
        let cp: Checkpoint =
            serde_json::from_slice(&dest.get(&checkpoint_key(&j.run)).unwrap()).unwrap();
        assert_eq!(cp.counters, report.counters);
        assert_eq!(cp.after_key.as_deref(), Some("k0249"));
        assert_eq!(dest.lines(&j.run).len(), 250);

        listing.failing.store(false, Ordering::SeqCst);
        let mut next = job(&format!("failed-report-{threads}-next"), false, threads);
        next.resume = Some(Resume {
            run: j.run.clone(),
            checkpoint: cp,
        });
        let done = within(30, "continued run", || {
            go_on(&next, &listing, &dest, &MemSpool)
        })
        .unwrap();
        listing.failing.store(true, Ordering::SeqCst);
        assert_eq!(done.state, RunState::Done);
        assert_eq!(done.counters.listed, 600);
        assert_eq!(done.counters.uploaded, 600);
        assert!(done.error.is_none());
        assert_eq!(
            dest.lines(&next.run).len(),
            350,
            "nothing recorded twice or lost"
        );

        // A session the same run may resume after writes its failed status, not the report.
        let again = job(&format!("failed-session-{threads}"), false, threads);
        assert!(go_on(&again, &listing, &dest, &MemSpool).is_err());
        assert!(dest.get(&report_key(&again.run)).is_none());
        let status: Status =
            serde_json::from_slice(&dest.get(&status_key(&again.run)).unwrap()).unwrap();
        assert_eq!(status.state, RunState::Failed);
        assert_eq!(status.counters.listed, 250);
    }

    let dest = MemDest::default();
    let watch = Watch::new(1_000, false);
    let mut last = Status::startup_failed("stalled-run", false, 1_000, 2_000, "");
    last.state = RunState::Running;
    last.last_error = None;
    last.counters.listed = 41;
    last.counters.uploaded = 40;
    last.counters.failed = 1;
    assert!(watch.write_status(last, |_| true));
    let why = "stalled: nothing read, sent or recorded for 15 min";
    watch
        .fail_stalled(&dest, "stalled-run", 900_000, why)
        .unwrap();
    let report: Report =
        serde_json::from_slice(&dest.get(&report_key("stalled-run")).unwrap()).unwrap();
    assert_eq!(report.state, RunState::Failed);
    assert_eq!(report.error.as_deref(), Some(why));
    assert_eq!(
        (
            report.counters.listed,
            report.counters.uploaded,
            report.counters.failed
        ),
        (41, 40, 1)
    );
    // Older readers ignore the new field; a report without it reads as before.
    let mut old = serde_json::to_value(&report).unwrap();
    old.as_object_mut().unwrap().remove("error");
    let back: Report = serde_json::from_value(old).unwrap();
    assert!(back.error.is_none());
}
