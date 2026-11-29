//! Ingest runs that go silent (docs/plans/ingest-stall.md): a panic in a worker fails one file
//! instead of hanging the run, the status moves on a timer while a giant file is read, the stall
//! watchdog ends a stuck run with a terminal status, a file larger than the spool goes through
//! concurrent multipart from a verified re-read, and a refusal's reason is kept, made safe.

use super::*;
use pigeon_ingest::immutable_multipart::{PART_BYTES, PartGauge, send_parts};
use pigeon_ingest::managed_destination::{MAX_BLOB, refusal, safe_detail};
use pigeon_ingest::manifest::{RunState, Status, status_key};
use pigeon_ingest::watch::{STALL_MS, Watch};
use std::time::{Duration, Instant};

/// A clock that runs a thousand times faster than the wall: 30 s of run time pass in 30 ms.
struct Fast(Instant);

impl Fast {
    fn new() -> Self {
        Self(Instant::now())
    }
}

impl Clock for Fast {
    fn now_ms(&self) -> i64 {
        1_000 + self.0.elapsed().as_millis() as i64 * 1000
    }
}

/// A source whose `open` panics for one key, as a bug on some unusual object would.
struct PanicOpen<'a> {
    inner: &'a MemSource,
    key: &'static str,
}

impl Source for PanicOpen<'_> {
    fn list(&self, after: Option<&str>, token: Option<&str>) -> Result<Page, Error> {
        self.inner.list(after, token)
    }
    fn open(&self, key: &str) -> Result<Box<dyn Read + Send>, Error> {
        assert!(key != self.key, "a planted panic while opening");
        self.inner.open(key)
    }
}

/// A destination whose blob write panics for one key.
struct PanicPut<'a> {
    inner: &'a MemDest,
    key: String,
}

impl Dest for PanicPut<'_> {
    fn head(&self, key: &str) -> Result<Option<Head>, Error> {
        self.inner.head(key)
    }
    fn put_blob(
        &self,
        key: &str,
        body: &mut dyn Read,
        size: u64,
        m: &Metrics,
    ) -> Result<(), Error> {
        assert!(key != self.key, "a planted panic while uploading");
        self.inner.put_blob(key, body, size, m)
    }
    fn put_object(&self, key: &str, body: &[u8], t: &str) -> Result<(), Error> {
        self.inner.put_object(key, body, t)
    }
    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        self.inner.get_object(key)
    }
}

fn source_of(objs: &[(&str, Vec<u8>)]) -> MemSource {
    MemSource {
        objs: objs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
        page: 100,
        jitter_us: 0,
    }
}

/// A panic while reading one object and another while uploading a second fail those two files
/// (after their retries); the run records every other object and ends `done`, where before the
/// coordinator waited forever for the dead worker's answer.
#[test]
fn ingest_a_panic_in_a_worker_fails_its_file_and_the_run_finishes() {
    let objs: Vec<(&str, Vec<u8>)> = vec![
        ("a", b"alpha".to_vec()),
        ("b-panic-read", b"bravo".to_vec()),
        ("c-panic-put", b"charlie".to_vec()),
        ("d", b"delta".to_vec()),
    ];
    let src = source_of(&objs);
    let reading = PanicOpen {
        inner: &src,
        key: "b-panic-read",
    };
    let mem = MemDest::default();
    let dest = PanicPut {
        inner: &mem,
        key: blob_key(&metrics(b"charlie").sha256),
    };
    let j = job("panics", false, 4);
    let report = std::thread::scope(|s| {
        let worker = s.spawn(|| {
            run(&Run {
                job: &j,
                source: &reading,
                dest: &dest,
                spool: &MemSpool,
                clock: &Fixed,
                stop: &AtomicBool::new(false),
                watch: None,
            })
        });
        let at = Instant::now();
        while !worker.is_finished() {
            if at.elapsed() > Duration::from_secs(60) {
                // The hung run cannot be joined, so a failed assertion would hang the suite.
                eprintln!("ingest_a_panic_in_a_worker: the run hung after a worker's panic");
                std::process::exit(101);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        worker.join().unwrap().unwrap()
    });
    assert_eq!(report.state, RunState::Done);
    assert_eq!(report.counters.listed, 4);
    assert_eq!(report.counters.failed, 2);
    assert_eq!(report.counters.uploaded, 2);
    let errors: Vec<String> = report
        .failures
        .iter()
        .map(|l| l.error.clone().unwrap_or_default())
        .collect();
    assert!(
        errors
            .iter()
            .any(|e| e.contains("reading the object stopped unexpectedly"))
            && errors
                .iter()
                .any(|e| e.contains("uploading the object stopped unexpectedly")),
        "{errors:?}"
    );
}

/// A part whose sending panics fails the file with an error, and gives its room in the
/// runner-wide gauge back: a later file with a gauge of one still sends.
#[test]
fn ingest_a_panic_sending_a_part_fails_the_file_and_frees_its_gauge() {
    let bytes = multipart_object(1, 10);
    let size = bytes.len() as u64;
    let gauge = PartGauge::new(1);
    for parallel in [1, 4] {
        let failed = send_parts(
            &mut Cursor::new(bytes.clone()),
            size,
            parallel,
            &gauge,
            &|n, _, _| {
                assert!(n != 2, "a planted panic while sending a part");
                Ok(())
            },
        );
        let Err(Error::Dest(e)) = failed else {
            panic!("a panicking part must fail the file: {failed:?}");
        };
        assert!(e.contains("part 2 stopped unexpectedly"), "{e}");
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|s| {
        s.spawn(|| {
            let sent = send_parts(
                &mut Cursor::new(bytes.clone()),
                size,
                4,
                &gauge,
                &|_, _, _| Ok(()),
            );
            let _ = tx.send(sent.is_ok());
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(30)),
            Ok(true),
            "a panicked part kept its room in the gauge"
        );
    });
}

/// A source whose one large object is read slowly, a chunk at a time.
struct Slow<'a> {
    inner: &'a MemSource,
    key: &'static str,
}

struct SlowRead {
    bytes: Cursor<Vec<u8>>,
}

impl Read for SlowRead {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        std::thread::sleep(Duration::from_millis(4));
        let n = buf.len().min(64 * 1024);
        self.bytes.read(&mut buf[..n])
    }
}

impl Source for Slow<'_> {
    fn list(&self, after: Option<&str>, token: Option<&str>) -> Result<Page, Error> {
        self.inner.list(after, token)
    }
    fn open(&self, key: &str) -> Result<Box<dyn Read + Send>, Error> {
        if key != self.key {
            return self.inner.open(key);
        }
        Ok(Box::new(SlowRead {
            bytes: Cursor::new(self.inner.objs[key].clone()),
        }))
    }
}

/// A destination that keeps every `status.json` it is given, in order.
struct Statuses<'a> {
    inner: &'a MemDest,
    seen: Mutex<Vec<Status>>,
}

impl Dest for Statuses<'_> {
    fn head(&self, key: &str) -> Result<Option<Head>, Error> {
        self.inner.head(key)
    }
    fn put_blob(
        &self,
        key: &str,
        body: &mut dyn Read,
        size: u64,
        m: &Metrics,
    ) -> Result<(), Error> {
        self.inner.put_blob(key, body, size, m)
    }
    fn put_object(&self, key: &str, body: &[u8], t: &str) -> Result<(), Error> {
        if key.ends_with("/status.json") {
            self.seen
                .lock()
                .unwrap()
                .push(serde_json::from_slice(body).unwrap());
        }
        self.inner.put_object(key, body, t)
    }
    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        self.inner.get_object(key)
    }
}

/// While a giant object at the head of the listing is read, nothing is recorded (objects are
/// recorded in listing order), yet `status.json` is written every 30 s of run time with the
/// bytes read so far: the console sees a live run, not a silent one.
#[test]
fn ingest_status_moves_on_a_timer_while_a_giant_file_is_read() {
    let giant: Vec<u8> = (0..6 * 1024 * 1024u32).map(|i| (i % 253) as u8).collect();
    let src = source_of(&[
        ("a-giant", giant.clone()),
        ("b", b"bravo".to_vec()),
        ("c", b"charlie".to_vec()),
    ]);
    let slow = Slow {
        inner: &src,
        key: "a-giant",
    };
    let mem = MemDest::default();
    let dest = Statuses {
        inner: &mem,
        seen: Mutex::new(Vec::new()),
    };
    let j = job("timer", false, 4);
    let report = run(&Run {
        job: &j,
        source: &slow,
        dest: &dest,
        spool: &MemSpool,
        clock: &Fast::new(),
        stop: &AtomicBool::new(false),
        watch: None,
    })
    .unwrap();
    assert_eq!(report.state, RunState::Done);
    assert_eq!(report.counters.uploaded, 3);
    let seen = dest.seen.lock().unwrap();
    let live: Vec<&Status> = seen
        .iter()
        .filter(|s| s.state == RunState::Running && s.counters.files == 0)
        .filter(|s| s.activity.as_ref().is_some_and(|a| a.bytes_read > 0))
        .collect();
    assert!(
        live.len() >= 2,
        "no timed status while the giant file was read: {} statuses",
        seen.len()
    );
    // The bytes read grow from one timed status to the next, below the giant file's size.
    let read: Vec<u64> = live
        .iter()
        .map(|s| s.activity.as_ref().unwrap().bytes_read)
        .collect();
    assert!(read.windows(2).all(|w| w[0] <= w[1]), "{read:?}");
    assert!(read[0] < giant.len() as u64, "{read:?}");
    let last = seen.last().unwrap();
    assert_eq!(last.state, RunState::Done);
    let activity = last.activity.as_ref().unwrap();
    assert!(activity.bytes_read >= giant.len() as u64);
    assert!(activity.bytes_sent >= giant.len() as u64);
}

/// A destination whose blob writes hang until released, as a request that never answers would.
struct Hang<'a> {
    inner: &'a MemDest,
    released: Mutex<bool>,
    wake: std::sync::Condvar,
}

impl Hang<'_> {
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.wake.notify_all();
    }
}

impl Dest for Hang<'_> {
    fn head(&self, key: &str) -> Result<Option<Head>, Error> {
        self.inner.head(key)
    }
    fn put_blob(
        &self,
        _key: &str,
        body: &mut dyn Read,
        _size: u64,
        _m: &Metrics,
    ) -> Result<(), Error> {
        let _ = body.read_to_end(&mut Vec::new());
        let mut released = self.released.lock().unwrap();
        while !*released {
            released = self.wake.wait(released).unwrap();
        }
        Err(Error::Dest("the request never answered".into()))
    }
    fn put_object(&self, key: &str, body: &[u8], t: &str) -> Result<(), Error> {
        self.inner.put_object(key, body, t)
    }
    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        self.inner.get_object(key)
    }
}

/// An upload that never answers leaves nothing moving. After [`STALL_MS`] the watchdog says so,
/// writes a terminal `failed` status with the reason, the live progress and the log, and the
/// engine, once it does return, cannot overwrite it with a later status.
#[test]
fn ingest_the_stall_watchdog_fails_a_stuck_run_with_a_terminal_status() {
    let src = source_of(&[("a", b"alpha".to_vec()), ("b", b"bravo".to_vec())]);
    let mem = MemDest::default();
    let dest = Hang {
        inner: &mem,
        released: Mutex::new(false),
        wake: std::sync::Condvar::new(),
    };
    let clock = Fast::new();
    let watch = Arc::new(Watch::new(clock.now_ms(), false));
    let j = job("stuck", false, 4);
    std::thread::scope(|s| {
        let engine = s.spawn(|| {
            run(&Run {
                job: &j,
                source: &src,
                dest: &dest,
                spool: &MemSpool,
                clock: &clock,
                stop: &AtomicBool::new(false),
                watch: Some(Arc::clone(&watch)),
            })
        });
        let at = Instant::now();
        let why = loop {
            if let Some(why) = watch.stalled(clock.now_ms(), STALL_MS) {
                break why;
            }
            assert!(at.elapsed() < Duration::from_secs(60), "never stalled");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(
            why.starts_with("stalled: nothing read, sent or recorded"),
            "{why}"
        );
        // Not before: a run that moved within the last 15 minutes is not stalled.
        assert!(
            watch
                .stalled(watch.activity().progress_ms + STALL_MS - 1, STALL_MS)
                .is_none()
        );
        let failed = watch
            .fail_stalled(&dest, "stuck", clock.now_ms(), &why)
            .unwrap();
        assert_eq!(failed.state, RunState::Failed);
        let stored: Status =
            serde_json::from_slice(&mem.get(&status_key("stuck")).unwrap()).unwrap();
        assert_eq!(stored.state, RunState::Failed);
        assert_eq!(stored.last_error.as_deref(), Some(why.as_str()));
        assert!(
            stored.log.iter().any(|l| l.starts_with("stalled:")),
            "{:?}",
            stored.log
        );
        let activity = stored.activity.unwrap();
        assert!(
            activity.in_flight >= 1 && activity.bytes_sent > 0,
            "{activity:?}"
        );
        // A terminal status is never stalled again.
        assert!(watch.stalled(clock.now_ms() + STALL_MS, STALL_MS).is_none());

        dest.release();
        let _ = engine.join().unwrap();
        let after: Status =
            serde_json::from_slice(&mem.get(&status_key("stuck")).unwrap()).unwrap();
        assert_eq!(
            after.state,
            RunState::Failed,
            "the engine overwrote the watchdog"
        );
    });
}

/// A source that answers different bytes of the same length from its second open on, as an
/// object replaced between the hash pass and the upload's re-read would.
struct Changing<'a> {
    inner: &'a MemSource,
    opened: Mutex<HashMap<String, u32>>,
}

impl Source for Changing<'_> {
    fn list(&self, after: Option<&str>, token: Option<&str>) -> Result<Page, Error> {
        self.inner.list(after, token)
    }
    fn open(&self, key: &str) -> Result<Box<dyn Read + Send>, Error> {
        let mut opened = self.opened.lock().unwrap();
        let n = opened.entry(key.to_string()).or_default();
        *n += 1;
        let mut bytes = self.inner.objs[key].clone();
        if *n > 1 {
            let last = bytes.len() - 1;
            bytes[last] ^= 0xff;
        }
        Ok(Box::new(Cursor::new(bytes)))
    }
}

/// The managed destination's multipart path in memory: parts of a file over [`MAX_BLOB`] go
/// through [`send_parts`] with four in flight to a [`FakeUpload`], whose checkpoint proves each
/// part's chain and publishes only the object's exact bytes; the end of the body is read once
/// more, as `ManagedDest` does, so a verified re-read fails there.
#[derive(Default)]
struct Multipart {
    inner: MemDest,
    gauge: PartGauge,
    published: Mutex<HashMap<String, Vec<u8>>>,
}

impl Dest for Multipart {
    fn head(&self, key: &str) -> Result<Option<Head>, Error> {
        self.inner.head(key)
    }
    fn put_blob(
        &self,
        key: &str,
        body: &mut dyn Read,
        size: u64,
        m: &Metrics,
    ) -> Result<(), Error> {
        if size <= MAX_BLOB {
            return self.inner.put_blob(key, body, size, m);
        }
        let upload = FakeUpload::new(&m.sha256, size);
        send_parts(body, size, 4, &self.gauge, &|n, prefix, part| {
            upload.part(n, prefix, part)
        })?;
        if body
            .read(&mut [0])
            .map_err(|e| Error::Dest(format!("could not verify the managed payload: {e}")))?
            != 0
        {
            return Err(Error::Dest("longer than its size".into()));
        }
        let bytes = upload
            .published()
            .ok_or_else(|| Error::Dest("upload is not ready".into()))?;
        self.published
            .lock()
            .unwrap()
            .insert(key.to_string(), bytes);
        Ok(())
    }
    fn parts_in_flight_max(&self) -> u64 {
        self.gauge.max()
    }
    fn put_object(&self, key: &str, body: &[u8], t: &str) -> Result<(), Error> {
        self.inner.put_object(key, body, t)
    }
    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        self.inner.get_object(key)
    }
}

/// docs/plans/ingest-stall.md, slice b: an object larger than the free spool is read once to
/// hash it with no copy kept (`over_spool`), then read again for the upload through a
/// [`Verify`](pigeon_ingest::engine::Verify) and sent as concurrent multipart parts, while the
/// small objects around it go on as usual. The published bytes are exactly the object's. A
/// source that changed between the two reads publishes nothing and fails the file.
#[test]
fn ingest_a_file_larger_than_the_spool_uploads_through_concurrent_multipart() {
    let giant = multipart_object(1, 4321);
    let size = giant.len() as u64;
    assert!(size > PART_BYTES);
    let src = source_of(&[
        ("a", b"alpha".to_vec()),
        ("b-giant", giant.clone()),
        ("c", b"charlie".to_vec()),
    ]);
    // Room for the small files only: the giant one is over the spool.
    let spool = SizedSpool {
        limit: 1024,
        budget: 1 << 20,
        free: 1 << 20,
    };
    for threads in [1, 4] {
        let dest = Multipart::default();
        let j = job(&format!("over-{threads}"), false, threads);
        let report = run(&Run {
            job: &j,
            source: &src,
            dest: &dest,
            spool: &spool,
            clock: &Fixed,
            stop: &AtomicBool::new(false),
            watch: None,
        })
        .unwrap();
        assert_eq!(report.state, RunState::Done, "threads {threads}");
        assert_eq!(report.counters.failed, 0, "{:?}", report.failures);
        assert_eq!(report.counters.uploaded, 3);
        let key = blob_key(&metrics(&giant).sha256);
        assert_eq!(
            dest.published.lock().unwrap().get(&key).map(Vec::len),
            Some(giant.len()),
        );
        assert!(
            dest.published.lock().unwrap()[&key] == giant,
            "the exact bytes"
        );
        let line = dest
            .inner
            .lines(&j.run)
            .into_iter()
            .find(|l| l.origin.key == "b-giant")
            .unwrap();
        assert!(
            line.flags
                .contains(&pigeon_ingest::archive::Flag::OverSpool)
        );
        assert!(dest.gauge.max() >= 2, "parts went one at a time");
    }

    let changing = Changing {
        inner: &src,
        opened: Mutex::new(HashMap::new()),
    };
    let dest = Multipart::default();
    let j = job("over-changed", false, 4);
    let report = run(&Run {
        job: &j,
        source: &changing,
        dest: &dest,
        spool: &spool,
        clock: &Fixed,
        stop: &AtomicBool::new(false),
        watch: None,
    })
    .unwrap();
    assert_eq!(report.state, RunState::Done);
    assert!(dest.published.lock().unwrap().is_empty());
    let failed: Vec<&ManifestLine> = report
        .failures
        .iter()
        .filter(|l| l.origin.key == "b-giant")
        .collect();
    assert_eq!(failed.len(), 1, "{:?}", report.failures);
}

/// A source whose every whole-object read slows to a trickle after `after` bytes (a byte per
/// read, a few milliseconds apart: never a read timeout, never done), as the two willowgraysen
/// runs saw on the same giant file. With `ranged`, a read from an offset goes at full speed.
struct Trickle<'a> {
    inner: &'a MemSource,
    after: usize,
    ranged: bool,
    ranged_opens: AtomicU64,
}

struct TrickleRead {
    bytes: Vec<u8>,
    at: usize,
    after: usize,
}

impl Read for TrickleRead {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.at >= self.bytes.len() || buf.is_empty() {
            return Ok(0);
        }
        let n = if self.at >= self.after {
            std::thread::sleep(Duration::from_millis(2));
            1
        } else {
            buf.len().min(self.after - self.at)
        };
        let n = n.min(self.bytes.len() - self.at);
        buf[..n].copy_from_slice(&self.bytes[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

impl Source for Trickle<'_> {
    fn list(&self, after: Option<&str>, token: Option<&str>) -> Result<Page, Error> {
        self.inner.list(after, token)
    }
    fn open(&self, key: &str) -> Result<Box<dyn Read + Send>, Error> {
        Ok(Box::new(TrickleRead {
            bytes: self.inner.objs[key].clone(),
            at: 0,
            after: self.after,
        }))
    }
    fn open_at(&self, key: &str, offset: u64) -> Result<Box<dyn Read + Send>, Error> {
        if offset == 0 {
            return self.open(key);
        }
        if !self.ranged {
            return Err(Error::NotBuilt("ranged source reads"));
        }
        self.ranged_opens.fetch_add(1, Ordering::SeqCst);
        let bytes = self.inner.objs[key][offset as usize..].to_vec();
        Ok(Box::new(Cursor::new(bytes)))
    }
}

/// A source read that trickles (bytes keep coming, too few to finish) no longer holds the run:
/// after under 1 MiB in 2 minutes of waiting it carries on from the byte it reached with a
/// ranged read. Both reads of a file larger than the spool (the hash pass and the verified
/// re-read for its concurrent multipart upload) do so, and the published bytes are exactly the
/// object's. A source without ranged reads fails the file after its retries instead, and the
/// run goes on.
#[test]
fn ingest_a_trickling_source_read_carries_on_from_where_it_stalled() {
    let giant = multipart_object(1, 4321);
    let src = source_of(&[
        ("a", b"alpha".to_vec()),
        ("b-giant", giant.clone()),
        ("c", b"charlie".to_vec()),
    ]);
    let spool = SizedSpool {
        limit: 1024,
        budget: 1 << 20,
        free: 1 << 20,
    };
    let trickle = Trickle {
        inner: &src,
        after: 3 * 1024 * 1024,
        ranged: true,
        ranged_opens: AtomicU64::new(0),
    };
    let dest = Multipart::default();
    let clock = Fast::new();
    let watch = Arc::new(Watch::new(clock.now_ms(), false));
    let j = job("trickle", false, 4);
    let report = run(&Run {
        job: &j,
        source: &trickle,
        dest: &dest,
        spool: &spool,
        clock: &clock,
        stop: &AtomicBool::new(false),
        watch: Some(Arc::clone(&watch)),
    })
    .unwrap();
    assert_eq!(report.state, RunState::Done);
    assert_eq!(report.counters.failed, 0, "{:?}", report.failures);
    assert_eq!(report.counters.uploaded, 3);
    let key = blob_key(&metrics(&giant).sha256);
    assert!(
        dest.published.lock().unwrap()[&key] == giant,
        "the exact bytes"
    );
    // The hash pass and the re-read each carried on once.
    assert_eq!(trickle.ranged_opens.load(Ordering::SeqCst), 2);
    assert!(
        watch
            .tail()
            .iter()
            .any(|l| l.contains("carries on from byte") && l.contains("the source read stalled")),
        "{:?}",
        watch.tail()
    );

    let unranged = Trickle {
        inner: &src,
        after: 3 * 1024 * 1024,
        ranged: false,
        ranged_opens: AtomicU64::new(0),
    };
    let dest = Multipart::default();
    let j = job("trickle-unranged", false, 4);
    let report = run(&Run {
        job: &j,
        source: &unranged,
        dest: &dest,
        spool: &spool,
        clock: &Fast::new(),
        stop: &AtomicBool::new(false),
        watch: None,
    })
    .unwrap();
    assert_eq!(report.state, RunState::Done);
    assert_eq!(report.counters.failed, 1);
    assert_eq!(report.counters.uploaded, 2);
    let error = report.failures[0].error.clone().unwrap_or_default();
    assert!(error.contains("the source read stalled"), "{error}");
}

/// The Durable Object's backstop: a run whose container still runs and whose status, written on
/// a timer by a current runner, is older than 20 minutes is stuck; an older runner's status
/// (no `activity`), a terminal one or a fresh one is not. The terminal record keeps the last
/// ten log lines.
#[test]
fn ingest_a_stale_timed_status_marks_a_stuck_container() {
    use pigeon_ingest::container_job::{STALE_MS, TERMINAL_LOG_LINES, stale, terminal_log};
    use pigeon_ingest::manifest::Activity;
    let status = |state, activity: bool, updated_ms| Status {
        run: "r".into(),
        state,
        dry_run: false,
        counters: Default::default(),
        started_ms: 0,
        updated_ms,
        read_rate: 0.0,
        eta_s: None,
        last_error: None,
        timings: None,
        activity: activity.then(Activity::default),
        log: Vec::new(),
    };
    let now = 100 * 60_000;
    let old = now - STALE_MS - 1;
    let why = stale(&status(RunState::Running, true, old), now).unwrap();
    assert!(
        why.starts_with("the runner stopped writing its status for 20 min"),
        "{why}"
    );
    assert!(stale(&status(RunState::Listing, true, old), now).is_some());
    assert!(stale(&status(RunState::Running, false, old), now).is_none());
    assert!(stale(&status(RunState::Running, true, now - STALE_MS), now).is_none());
    for state in [RunState::Done, RunState::Failed, RunState::Stopped] {
        assert!(stale(&status(state, true, old), now).is_none());
    }
    let log: Vec<String> = (0..25).map(|i| format!("line {i}")).collect();
    let kept = terminal_log(&log);
    assert_eq!(kept.len(), TERMINAL_LOG_LINES);
    assert_eq!(kept.last().map(String::as_str), Some("line 24"));
}

/// A Data Worker refusal keeps its status and a short reason, never a URL, a query, an upload
/// ID, a provider's HTML page or more than 160 characters.
#[test]
fn ingest_a_refusal_keeps_a_short_safe_reason() {
    let upload_id = "AAbbCCddEEffGGhhIIjjKKllMMnnOOpp-qq_rr";
    let body = format!(
        r#"{{"error":"D1_ERROR: statement too long for upload {upload_id} at https://x.example/a?uploadId={upload_id}"}}"#
    );
    let text = refusal(500, body.as_bytes());
    assert_eq!(
        text,
        "HTTP 500: D1_ERROR: statement too long for upload ... at"
    );
    assert!(!text.contains(upload_id));
    // The Worker's `{"state": ...}` replies, plain text, HTML and nothing.
    assert_eq!(
        refusal(
            409,
            br#"{"state":"part sequence, size or digest does not match"}"#
        ),
        "HTTP 409: part sequence, size or digest does not match"
    );
    assert_eq!(
        refusal(500, b"INTERNAL SERVER ERROR"),
        "HTTP 500: INTERNAL SERVER ERROR"
    );
    assert_eq!(
        refusal(502, b"<html><body>Bad gateway</body></html>"),
        "HTTP 502"
    );
    assert_eq!(refusal(500, b""), "HTTP 500");
    let long = "word ".repeat(100);
    assert_eq!(safe_detail(&long).len(), 160);
    assert_eq!(safe_detail("a\nb\tc\u{7}d"), "a b cd");
}
